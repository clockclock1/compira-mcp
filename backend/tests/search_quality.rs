//! Ranking guarantees for `search_components`.
//!
//! These tests pin the behaviour reported from the live MCP endpoint: a query
//! for `button` used to return `space/_example/break-line.vue` and unrelated
//! `page` components instead of the actual button components.

use compira_mcp::db::{Component, Database, PropDef};

fn setup_db() -> (Database, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("temp dir");
    let db = Database::open(&dir.path().join("search.db").to_string_lossy()).expect("open db");
    (db, dir)
}

fn component(library_id: &str, name: &str, file_path: &str) -> Component {
    Component {
        id: uuid::Uuid::new_v4().to_string(),
        library_id: library_id.to_string(),
        name: name.to_string(),
        file_path: file_path.to_string(),
        framework: "vue".into(),
        description: None,
        props: Vec::<PropDef>::new(),
        events: vec![],
        slots: vec![],
        tags: vec!["vue".into()],
    }
}

fn make_library(db: &Database, id: &str, name: &str) {
    db.create_library_with_id(id, name, "", "main", "", None, "git")
        .expect("create library");
}

/// Seed one library with a real button, a demo that merely mentions buttons,
/// and an unrelated component whose body contains the word too.
fn seed(db: &Database) {
    make_library(db, "lib-1", "TDesign");
    let entries = vec![
        (
            "button",
            "packages/components/button/src/button.vue",
            "<template><button class=\"t-button\"><slot /></button></template>",
        ),
        (
            "break-line",
            "packages/components/space/_example/break-line.vue",
            "<template><t-space break-line><t-button>Button</t-button><t-button>Button</t-button></t-space></template>",
        ),
        (
            "page",
            "apps/ssr-testing/app/roving-focus/page.tsx",
            "export default function Page() { return <div>button</div> }",
        ),
    ];
    let bundles = entries
        .into_iter()
        .map(|(name, file_path, source)| {
            (
                component("lib-1", name, file_path),
                source.to_string(),
                String::new(),
                Vec::new(),
            )
        })
        .collect::<Vec<_>>();
    db.upsert_components_batch("TDesign", &bundles)
        .expect("seed components");
}

#[test]
fn exact_component_name_ranks_first() {
    let (db, _dir) = setup_db();
    seed(&db);

    let results = db.search_components("button", None, 10).expect("search");

    assert!(!results.is_empty(), "search must return hits");
    assert_eq!(
        results[0].name,
        "button",
        "the component actually named `button` must outrank demo snippets, got {:?}",
        results.iter().map(|r| r.name.clone()).collect::<Vec<_>>()
    );
}

#[test]
fn prefix_query_matches_component_identifiers() {
    let (db, _dir) = setup_db();
    seed(&db);

    // Previously an exact-token OR query required the whole word.
    let results = db.search_components("butt", None, 10).expect("search");
    assert!(
        results.iter().any(|r| r.name == "button"),
        "prefix query must still find `button`, got {:?}",
        results.iter().map(|r| r.name.clone()).collect::<Vec<_>>()
    );
}

#[test]
fn library_filter_is_respected() {
    let (db, _dir) = setup_db();
    seed(&db);

    let hits = db
        .search_components("button", Some("lib-1"), 10)
        .expect("search");
    assert!(hits.iter().all(|r| r.library_id == "lib-1"));

    let misses = db
        .search_components("button", Some("lib-does-not-exist"), 10)
        .expect("search");
    assert!(misses.is_empty(), "unknown library must yield no hits");
}

#[test]
fn empty_or_operator_only_queries_are_safe() {
    let (db, _dir) = setup_db();
    seed(&db);

    for query in ["", "   ", "*", "\"", "AND OR NOT", "a"] {
        let results = db
            .search_components(query, None, 10)
            .unwrap_or_else(|e| panic!("query {query:?} must not error: {e}"));
        assert!(
            results.is_empty(),
            "query {query:?} should not match anything"
        );
    }
}

#[test]
fn non_positive_limit_returns_no_rows() {
    let (db, _dir) = setup_db();
    seed(&db);

    assert!(db.search_components("button", None, 0).unwrap().is_empty());
    assert!(db.search_components("button", None, -5).unwrap().is_empty());
}

#[test]
fn prop_names_are_searchable() {
    let (db, _dir) = setup_db();
    make_library(&db, "lib-2", "Vant");
    let mut comp = component("lib-2", "slider", "src/slider/slider.vue");
    comp.props.push(PropDef {
        name: "stepValue".into(),
        r#type: Some("number".into()),
        default: None,
        required: false,
        description: None,
    });
    let bundle = (
        comp,
        "<template><div /></template>".to_string(),
        String::new(),
        Vec::new(),
    );
    db.upsert_components_batch("Vant", &[bundle]).unwrap();

    let results = db.search_components("stepValue", None, 5).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].name, "slider");
}

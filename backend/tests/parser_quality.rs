use std::fs;

use compira_mcp::parser::{
    collect_component_paths, is_component_rel_path, parse_component_file, scan_and_parse_directory,
};
use tempfile::tempdir;

#[test]
fn deduplicates_props_and_keeps_the_most_complete_definition() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("FancyButton.tsx");
    fs::write(
        &path,
        r#"
        interface FancyButtonProps {
          size?: string;
          disabled?: boolean;
        }
        /** Fancy button */
        export function FancyButton(props: FancyButtonProps) {
          return <button className={props.size} />;
        }
        "#,
    )
    .unwrap();

    let (component, _, _, _) = parse_component_file("test", dir.path(), "FancyButton.tsx").unwrap();

    assert_eq!(component.name, "FancyButton");
    let size = component
        .props
        .iter()
        .filter(|p| p.name == "size")
        .collect::<Vec<_>>();
    assert_eq!(size.len(), 1, "duplicate prop should be merged");
}

#[test]
fn extracts_named_and_default_vue_slots_without_duplicating_default() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("Card.vue");
    fs::write(
        &path,
        r#"
        <template>
          <section>
            <slot name="header" />
            <slot />
            <div><slot name="footer" /></div>
          </section>
        </template>
        <script setup lang="ts">
        defineOptions({ name: 'SmartCard' })
        </script>
        "#,
    )
    .unwrap();

    let (component, _, _, _) = parse_component_file("test", dir.path(), "Card.vue").unwrap();

    assert_eq!(component.name, "SmartCard");
    assert_eq!(
        component
            .slots
            .iter()
            .map(|slot| slot.name.as_str())
            .collect::<Vec<_>>(),
        vec!["default", "footer", "header"]
    );
}

#[test]
fn rejects_placeholder_component_names() {
    let dir = tempdir().unwrap();
    let vue_path = dir.path().join("card/index.vue");
    fs::create_dir_all(vue_path.parent().unwrap()).unwrap();
    fs::write(
        &vue_path,
        "<template><div /></template><script setup>defineOptions({ name: 'index' })</script>",
    )
    .unwrap();

    let (component, _, _, _) = parse_component_file("test", dir.path(), "card/index.vue").unwrap();
    assert!(!component.name.is_empty());
    assert_ne!(component.name, "index");
    assert_ne!(component.name, "Unknown");
    assert_eq!(component.name, "card");
}

#[test]
fn detects_class_based_components() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("date-picker.ts");
    fs::write(
        &path,
        r#"
        export class DatePickerElement {
          @property({ type: String }) value = '';
        }
        "#,
    )
    .unwrap();

    let (component, _, _, _) = parse_component_file("test", dir.path(), "date-picker.ts").unwrap();
    assert_eq!(component.name, "DatePickerElement");
}

#[test]
fn bulk_scan_skips_demo_and_test_files() {
    let dir = tempdir().unwrap();
    for rel in [
        "src/components/Button.vue",
        "docs/demo/Demo.vue",
        "src/components/Button.test.tsx",
        "src/utils/index.ts",
    ] {
        let path = dir.path().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "<template><button /></template>").unwrap();
    }

    let paths = collect_component_paths(dir.path(), true);
    assert!(paths.contains(&"src/components/Button.vue".to_string()));
    assert!(!paths.iter().any(|p| p.contains("Demo.vue")));
    assert!(!paths.iter().any(|p| p.ends_with(".test.tsx")));
    assert!(!paths.contains(&"src/utils/index.ts".to_string()));

    assert!(is_component_rel_path("src/components/Button.vue", true));
    assert!(!is_component_rel_path("docs/demo/Demo.vue", true));

    let parsed = scan_and_parse_directory("test", dir.path()).unwrap();
    assert_eq!(parsed.len(), 1);
}

#[test]
fn collects_vue_ecosystem_paths_from_src_and_packages() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let paths = [
        "src/components/AppButton.vue",
        "packages/theme/src/ThemeProvider.ts",
        "packages/input/src/InputField.mjs",
        "docs/examples/Demo.vue",
        "src/examples/Example.vue",
    ];
    for path in paths {
        let full = root.join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(&full, "<template><div /></template>").unwrap();
    }

    let mut found = collect_component_paths(root, true);
    found.sort();
    assert!(found.iter().any(|p| p.ends_with("AppButton.vue")));
    assert!(found.iter().any(|p| p.ends_with("ThemeProvider.ts")));
    assert!(found.iter().any(|p| p.ends_with("InputField.mjs")));
    assert!(!found.iter().any(|p| p.contains("docs/examples")));
    assert!(!found.iter().any(|p| p.contains("src/examples")));
}

#[test]
fn excludes_underscore_example_directories_and_demo_file_names() {
    // TDesign / Element Plus style demo folders.
    assert!(!is_component_rel_path(
        "packages/components/space/_example/break-line.vue",
        true
    ));
    assert!(!is_component_rel_path(
        "packages/components/button/_examples/basic.vue",
        true
    ));
    assert!(!is_component_rel_path(
        "packages/components/dialog/_demo/index.vue",
        true
    ));
    // Demo-ish file names outside those folders.
    assert!(!is_component_rel_path(
        "src/components/button/button.example.vue",
        true
    ));
    assert!(!is_component_rel_path(
        "src/components/button/button_demo.vue",
        true
    ));
    // Real components nested next to demo folders still pass.
    assert!(is_component_rel_path(
        "packages/components/button/src/button.vue",
        true
    ));
}

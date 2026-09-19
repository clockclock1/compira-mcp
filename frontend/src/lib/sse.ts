import { getToken, clearToken } from "../api/client";

export type SseHandlers = {
  onEvent?: (event: string, data: string) => void;
  onError?: (err: Error) => void;
  onOpen?: () => void;
};

/**
 * Authenticated SSE via fetch (EventSource cannot set Authorization).
 * Returns an abort function. Falls back to calling onError so callers can poll.
 */
export function openSse(path: string, handlers: SseHandlers): () => void {
  const ac = new AbortController();
  const token = getToken();

  (async () => {
    try {
      const res = await fetch(`/api${path}`, {
        headers: {
          Accept: "text/event-stream",
          ...(token ? { Authorization: `Bearer ${token}` } : {}),
        },
        signal: ac.signal,
      });
      if (res.status === 401) {
        clearToken();
        window.location.href = "/login";
        throw new Error("未登录或会话已过期");
      }
      if (!res.ok || !res.body) {
        throw new Error(await res.text().catch(() => res.statusText));
      }
      handlers.onOpen?.();

      const reader = res.body.getReader();
      const decoder = new TextDecoder();
      let buffer = "";
      let eventName = "message";
      let dataLines: string[] = [];

      const flush = () => {
        if (dataLines.length === 0) {
          eventName = "message";
          return;
        }
        const data = dataLines.join("\n");
        handlers.onEvent?.(eventName, data);
        eventName = "message";
        dataLines = [];
      };

      while (true) {
        const { done, value } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true });
        const parts = buffer.split(/\r?\n/);
        buffer = parts.pop() ?? "";
        for (const line of parts) {
          if (line === "") {
            flush();
            continue;
          }
          if (line.startsWith(":")) continue;
          if (line.startsWith("event:")) {
            eventName = line.slice(6).trim();
          } else if (line.startsWith("data:")) {
            dataLines.push(line.slice(5).trimStart());
          }
        }
      }
      if (!ac.signal.aborted) {
        handlers.onError?.(new Error("SSE stream closed"));
      }
    } catch (e) {
      if (ac.signal.aborted) return;
      handlers.onError?.(e instanceof Error ? e : new Error(String(e)));
    }
  })();

  return () => ac.abort();
}

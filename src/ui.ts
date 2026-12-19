type Child = Node | string | number | null | undefined | false | Child[];
type Props = Record<string, unknown> & { class?: string; style?: string };

/** Tiny DOM builder: h("div", {class: "x", onclick: fn}, children...) */
export function h<K extends keyof HTMLElementTagNameMap>(tag: K, props: Props | null = null, ...children: Child[]): HTMLElementTagNameMap[K] {
  const el = document.createElement(tag);
  if (props) {
    for (const [k, v] of Object.entries(props)) {
      if (v == null || v === false) continue;
      if (k.startsWith("on") && typeof v === "function") el.addEventListener(k.slice(2), v as EventListener);
      else if (k === "class") el.className = String(v);
      else if (k === "style") el.setAttribute("style", String(v));
      else if (k in el && typeof v !== "string") (el as unknown as Record<string, unknown>)[k] = v;
      else el.setAttribute(k, v === true ? "" : String(v));
    }
  }
  append(el, children);
  return el;
}

function append(el: Node, children: Child[]) {
  for (const c of children) {
    if (c == null || c === false) continue;
    if (Array.isArray(c)) append(el, c);
    else el.appendChild(c instanceof Node ? c : document.createTextNode(String(c)));
  }
}

export function clear(el: Element) {
  while (el.firstChild) el.removeChild(el.firstChild);
}

export function toast(msg: string, kind: "ok" | "err" | "info" = "info", ms = 3500) {
  const host = document.getElementById("toasts")!;
  const t = h("div", { class: `toast ${kind}` }, msg);
  host.appendChild(t);
  setTimeout(() => t.classList.add("out"), ms);
  setTimeout(() => t.remove(), ms + 400);
}

export function errText(e: unknown): string {
  return typeof e === "string" ? e : e instanceof Error ? e.message : JSON.stringify(e);
}

export function modal(title: string, body: Node, actions: { label: string; kind?: string; onClick: () => unknown | Promise<unknown> }[]) {
  const back = h("div", { class: "modal-back" });
  const close = () => back.remove();
  const box = h(
    "div",
    { class: "modal" },
    h("div", { class: "modal-head" }, h("h3", null, title), h("button", { class: "icon-btn", onclick: close, title: "Close" }, "✕")),
    h("div", { class: "modal-body" }, body),
    h(
      "div",
      { class: "modal-actions" },
      actions.map((a) =>
        h(
          "button",
          {
            class: `btn ${a.kind ?? ""}`,
            onclick: async (ev: Event) => {
              const b = ev.currentTarget as HTMLButtonElement;
              b.disabled = true;
              try {
                const r = await a.onClick();
                if (r !== false) close();
              } catch (e) {
                toast(errText(e), "err", 6000);
              } finally {
                b.disabled = false;
              }
            },
          },
          a.label,
        ),
      ),
    ),
  );
  back.appendChild(box);
  back.addEventListener("mousedown", (e) => { if (e.target === back) close(); });
  document.body.appendChild(back);
  return close;
}

export function confirmBox(title: string, text: string, okLabel = "OK", danger = false): Promise<boolean> {
  return new Promise((resolve) => {
    let done = false;
    const close = modal(title, h("p", null, text), [
      { label: "Cancel", onClick: () => { done = true; resolve(false); } },
      { label: okLabel, kind: danger ? "danger" : "primary", onClick: () => { done = true; resolve(true); } },
    ]);
    const obs = new MutationObserver(() => {
      if (!document.body.contains(document.querySelector(".modal-back"))) { if (!done) resolve(false); obs.disconnect(); }
    });
    obs.observe(document.body, { childList: true });
    void close;
  });
}

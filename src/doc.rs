//! `oberih doc` — документація з коментарів `///` (елементи) і `//!` (модуль).
//!
//! Нічого не виконує: лише лексер + парсер. Коментарі `///` над оголошенням стають його
//! описом, блоки коду в ``` лишаються як є. Видає Markdown (за замовчуванням) або HTML.
//! `--check` — перевірка покриття: усі публічні елементи мають бути задокументовані.

use crate::formatter::{fn_modifiers, fn_signature, fmt_type};
use crate::lexer::{Comment, Lexer};
use crate::parser::ast::*;
use crate::parser::Parser;
use std::collections::HashMap;

pub struct Entry {
    pub kind: &'static str,
    pub name: String,
    pub sig: String,
    pub mods: Vec<String>,
    pub doc: String,
    pub line: usize,
    pub members: Vec<Entry>,
}

pub struct ModuleDoc {
    pub doc: String,
    pub entries: Vec<Entry>,
    pub tests: usize,
}

/// Збирає `///`-блок, що закінчується на рядку `line - 1` (без порожніх рядків між ним і елементом).
fn doc_above(by_line: &HashMap<usize, &Comment>, line: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut l = line;
    while l > 1 {
        match by_line.get(&(l - 1)) {
            Some(c) if c.text.starts_with("///") && !c.text.starts_with("////") => {
                lines.push(strip(&c.text[3..]));
                l -= 1;
            }
            _ => break,
        }
    }
    lines.reverse();
    lines.join("\n").trim().to_string()
}

fn strip(s: &str) -> String { s.strip_prefix(' ').unwrap_or(s).trim_end().to_string() }

pub fn extract(src: &str, include_private: bool) -> Result<ModuleDoc, String> {
    let (tokens, comments) = Lexer::new(src).tokenize_with_comments()
        .map_err(|e| format!("{}", e))?;
    let program = Parser::new(tokens).parse_program()
        .map_err(|e| format!("Синтаксична помилка на {}:{}: {}", e.line, e.col, e.message))?;
    let by_line: HashMap<usize, &Comment> =
        comments.iter().filter(|c| !c.trailing).map(|c| (c.line, c)).collect();

    // Документація модуля: `//!` на початку файлу, до першого елемента.
    let first_line = program.items.iter().map(item_line).min().unwrap_or(usize::MAX);
    let module_doc = comments.iter()
        .filter(|c| !c.trailing && c.line < first_line && c.text.starts_with("//!"))
        .map(|c| strip(&c.text[3..]))
        .collect::<Vec<_>>().join("\n").trim().to_string();

    let mut entries: Vec<Entry> = Vec::new();
    let mut methods: Vec<(String, Entry)> = Vec::new();
    let mut tests = 0usize;
    for item in &program.items {
        match item {
            Item::Import(_) => {}
            Item::Fn(f) => {
                if f.name.starts_with("test \"") { tests += 1; continue; }
                if f.is_private && !include_private { continue; }
                let e = Entry {
                    kind: if f.method_of.is_some() { "метод" } else { "fn" },
                    name: f.name.clone(), sig: fn_signature(f), mods: fn_modifiers(f),
                    doc: doc_above(&by_line, f.span.line), line: f.span.line, members: vec![],
                };
                match &f.method_of {
                    Some(owner) => methods.push((owner.clone(), e)),
                    None => entries.push(e),
                }
            }
            Item::Struct(s) => {
                if s.is_private && !include_private { continue; }
                let fields = s.fields.iter()
                    .map(|fl| format!("    {}: {}", fl.name, fmt_type(&fl.ty))).collect::<Vec<_>>().join("\n");
                let g = if s.type_params.is_empty() { String::new() } else { format!("<{}>", s.type_params.join(", ")) };
                entries.push(Entry {
                    kind: "struct", name: s.name.clone(),
                    sig: format!("struct {}{} {{\n{}\n}}", s.name, g, fields),
                    mods: vec![], doc: doc_above(&by_line, s.span.line), line: s.span.line, members: vec![],
                });
            }
            Item::Enum(en) => {
                let vars = en.variants.iter().enumerate().map(|(i, v)| {
                    let p = en.payloads.get(i).filter(|p| !p.is_empty())
                        .map(|p| format!("({})", p.iter().map(fmt_type).collect::<Vec<_>>().join(", ")))
                        .unwrap_or_default();
                    format!("    {}{}", v, p)
                }).collect::<Vec<_>>().join("\n");
                entries.push(Entry {
                    kind: "enum", name: en.name.clone(),
                    sig: format!("enum {} {{\n{}\n}}", en.name, vars),
                    mods: vec![], doc: doc_above(&by_line, en.span.line), line: en.span.line, members: vec![],
                });
            }
            Item::Interface(i) => {
                let ms = i.methods.iter().map(|m| {
                    let ps: Vec<String> = std::iter::once("self".to_string())
                        .chain(m.params.iter().map(|p| format!("{}: {}", p.name, fmt_type(&p.ty)))).collect();
                    format!("    fn {}({}) -> {}", m.name, ps.join(", "), fmt_type(&m.return_type))
                }).collect::<Vec<_>>().join("\n");
                entries.push(Entry {
                    kind: "interface", name: i.name.clone(),
                    sig: format!("interface {} {{\n{}\n}}", i.name, ms),
                    mods: vec![], doc: doc_above(&by_line, i.span.line), line: i.span.line, members: vec![],
                });
            }
        }
    }
    // Методи — під своєю структурою; якщо структури немає серед публічних — окремо.
    for (owner, m) in methods {
        match entries.iter_mut().find(|e| e.kind == "struct" && e.name == owner) {
            Some(s) => s.members.push(m),
            None => if include_private { entries.push(m) },
        }
    }
    Ok(ModuleDoc { doc: module_doc, entries, tests })
}

fn item_line(i: &Item) -> usize {
    match i {
        Item::Import(x) => x.span.line, Item::Fn(x) => x.span.line, Item::Struct(x) => x.span.line,
        Item::Enum(x) => x.span.line, Item::Interface(x) => x.span.line,
    }
}

/// Публічні елементи (і методи) без опису: `(рядок, назва)`.
pub fn undocumented(m: &ModuleDoc) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for e in &m.entries {
        if e.doc.is_empty() { out.push((e.line, e.name.clone())); }
        for x in &e.members { if x.doc.is_empty() { out.push((x.line, x.name.clone())); } }
    }
    out
}

const GROUPS: [(&str, &str); 4] =
    [("struct", "Структури"), ("enum", "Переліки"), ("interface", "Інтерфейси"), ("fn", "Функції")];

pub fn render_markdown(title: &str, m: &ModuleDoc) -> String {
    let mut o = format!("# {}\n\n", title);
    if !m.doc.is_empty() { o.push_str(&m.doc); o.push_str("\n\n"); }
    for (kind, heading) in GROUPS {
        let es: Vec<&Entry> = m.entries.iter().filter(|e| e.kind == kind || (kind == "fn" && e.kind == "метод")).collect();
        if es.is_empty() { continue; }
        o.push_str(&format!("## {}\n\n", heading));
        for e in es { md_entry(&mut o, e, 3); }
    }
    if m.tests > 0 { o.push_str(&format!("_Тестів у файлі: {}_\n", m.tests)); }
    o
}

fn md_entry(o: &mut String, e: &Entry, level: usize) {
    o.push_str(&format!("{} `{}`\n\n```obh\n{}\n```\n\n", "#".repeat(level), e.name, e.sig));
    if !e.mods.is_empty() {
        o.push_str(&format!("Гарантії: {}\n\n", e.mods.iter().map(|m| format!("`{}`", m)).collect::<Vec<_>>().join(", ")));
    }
    if !e.doc.is_empty() { o.push_str(&e.doc); o.push_str("\n\n"); }
    for x in &e.members { md_entry(o, x, level + 1); }
}

fn esc(s: &str) -> String { s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;") }

fn inline(s: &str) -> String {
    let mut out = String::new();
    for (i, part) in esc(s).split('`').enumerate() {
        if i % 2 == 1 { out.push_str(&format!("<code>{}</code>", part)); } else { out.push_str(part); }
    }
    out
}

/// Мінімальний Markdown → HTML для описів: абзаци, `- ` списки, ``` блоки, `код`.
fn md_to_html(text: &str) -> String {
    let (mut o, mut para, mut in_code, mut in_list) = (String::new(), Vec::<String>::new(), false, false);
    let flush = |o: &mut String, para: &mut Vec<String>| {
        if !para.is_empty() { o.push_str(&format!("<p>{}</p>\n", inline(&para.join(" ")))); para.clear(); }
    };
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            flush(&mut o, &mut para);
            if in_list { o.push_str("</ul>\n"); in_list = false; }
            o.push_str(if in_code { "</code></pre>\n" } else { "<pre><code>" });
            in_code = !in_code;
            continue;
        }
        if in_code { o.push_str(&esc(line)); o.push('\n'); continue; }
        if let Some(item) = line.trim_start().strip_prefix("- ") {
            flush(&mut o, &mut para);
            if !in_list { o.push_str("<ul>\n"); in_list = true; }
            o.push_str(&format!("<li>{}</li>\n", inline(item)));
        } else if line.trim().is_empty() {
            flush(&mut o, &mut para);
            if in_list { o.push_str("</ul>\n"); in_list = false; }
        } else {
            if in_list { o.push_str("</ul>\n"); in_list = false; }
            para.push(line.trim().to_string());
        }
    }
    flush(&mut o, &mut para);
    if in_list { o.push_str("</ul>\n"); }
    if in_code { o.push_str("</code></pre>\n"); }
    o
}

const CSS: &str = "body{font:16px/1.55 system-ui,sans-serif;max-width:50rem;margin:2rem auto;padding:0 1rem;color:#222;background:#fff}\
pre{background:#f4f4f6;padding:.7rem .9rem;border-radius:6px;overflow:auto}code{font-family:ui-monospace,monospace}\
h3{margin-top:2rem;border-top:1px solid #ddd;padding-top:1rem}.mods code{background:#eef;padding:1px 5px;border-radius:4px}\
@media(prefers-color-scheme:dark){body{background:#16181d;color:#e6e6e6}pre{background:#23262d}h3{border-color:#333}.mods code{background:#2a2f45}}";

pub fn html_page(title: &str, body: &str) -> String {
    format!("<!doctype html>\n<html lang=\"uk\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
<title>{}</title><style>{}</style></head><body>\n{}</body></html>\n", esc(title), CSS, body)
}

pub fn render_html(title: &str, m: &ModuleDoc) -> String {
    let mut o = format!("<h1>{}</h1>\n", esc(title));
    o.push_str(&md_to_html(&m.doc));
    for (kind, heading) in GROUPS {
        let es: Vec<&Entry> = m.entries.iter().filter(|e| e.kind == kind || (kind == "fn" && e.kind == "метод")).collect();
        if es.is_empty() { continue; }
        o.push_str(&format!("<h2>{}</h2>\n", heading));
        for e in es { html_entry(&mut o, e, 3); }
    }
    if m.tests > 0 { o.push_str(&format!("<p><em>Тестів у файлі: {}</em></p>\n", m.tests)); }
    html_page(title, &o)
}

fn html_entry(o: &mut String, e: &Entry, level: usize) {
    let h = level.min(6);
    o.push_str(&format!("<h{h} id=\"{}\"><code>{}</code></h{h}>\n<pre><code>{}</code></pre>\n", esc(&e.name), esc(&e.name), esc(&e.sig), h = h));
    if !e.mods.is_empty() {
        o.push_str(&format!("<p class=\"mods\">Гарантії: {}</p>\n", e.mods.iter().map(|m| format!("<code>{}</code>", esc(m))).collect::<Vec<_>>().join(" ")));
    }
    o.push_str(&md_to_html(&e.doc));
    for x in &e.members { html_entry(o, x, level + 1); }
}

pub fn summary(m: &ModuleDoc) -> String {
    m.doc.lines().next().unwrap_or("").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = "//! Утиліти геометрії.\n//! Другий рядок.\n\nimport \"x.obh\"\n\n/// Точка на площині.\nstruct Point {\n    x: Number\n    y: Number\n}\n\n/// Відстань до початку.\n///\n/// ```obh\n/// Point{x: 3, y: 4}.dist()\n/// ```\nfn Point.dist(self: Point) -> Number {\n    return 1\n}\n\nfn undocumented() -> Nil {\n}\n\nprivate fn hidden() -> Nil {\n}\n\n/// Не докситься: порожній рядок нижче.\n\nfn detached() -> Nil {\n}\n\ntest \"t\" {\n}\n";

    #[test]
    fn extracts_docs_members_and_module_doc() {
        let m = extract(SRC, false).unwrap();
        assert_eq!(m.doc, "Утиліти геометрії.\nДругий рядок.");
        assert_eq!(m.tests, 1);
        let names: Vec<_> = m.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["Point", "undocumented", "detached"]); // private і test пропущені
        assert_eq!(m.entries[0].doc, "Точка на площині.");
        assert_eq!(m.entries[0].members[0].name, "Point.dist");
        assert!(m.entries[0].members[0].doc.contains("```obh"));
        assert_eq!(m.entries[2].doc, ""); // відірваний порожнім рядком
        let missing: Vec<_> = undocumented(&m).into_iter().map(|x| x.1).collect();
        assert_eq!(missing, ["undocumented", "detached"]);
        assert!(extract(SRC, true).unwrap().entries.iter().any(|e| e.name == "hidden"));
    }

    #[test]
    fn markdown_and_html_render() {
        let m = extract(SRC, false).unwrap();
        let md = render_markdown("geo.obh", &m);
        assert!(md.contains("## Структури") && md.contains("#### `Point.dist`") && md.contains("fn Point.dist(self: Point) -> Number"));
        let html = render_html("geo.obh", &m);
        assert!(html.contains("<h1>geo.obh</h1>") && html.contains("<pre><code>"));
        assert!(!html.contains("<script"));
        let evil = extract("/// <script>alert(1)</script> `a<b`\nfn f() -> Nil {\n}\n", false).unwrap();
        let h = render_html("x", &evil);
        assert!(!h.contains("<script>alert") && h.contains("&lt;script&gt;") && h.contains("<code>a&lt;b</code>"));
    }

    #[test]
    fn syntax_error_is_reported() {
        assert!(extract("fn (", false).is_err());
    }
}

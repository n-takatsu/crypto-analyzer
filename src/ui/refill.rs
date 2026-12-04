//! 断った送信のフォームに、送った値を入れ直す（入力の漏れや誤りで断ったときに、入れ直さずに直せるように）。
//!
//! 画面の HTML はこのモジュールの外で決まった形（`App::form` が作る `<form>`、`name="…"` の付いた
//! `<input>`・`<select>`）で作るので、その形だけを扱う。合言葉の確認値（`csrf`）などの hidden の欄は
//! 変えない。

use super::{Form, esc};

/// `page` の中で送り先が `action` のフォーム（ちょうど 1 つあるとき）に送った値を入れ直し、
/// その直前に `notice` を置いたページを返す。そのフォームがない・複数あるときは `None`。
pub(super) fn refill(page: &str, action: &str, form: &Form, notice: &str) -> Option<String> {
    let open = format!("<form method=\"post\" action=\"{action}\">");
    if page.matches(open.as_str()).count() != 1 {
        return None;
    }
    let start = page.find(open.as_str())?;
    let end = start + page[start..].find("</form>")?;
    let filled = fill(&page[start..end], form);
    Some(format!(
        "{}{notice}{filled}{}",
        &page[..start],
        &page[end..]
    ))
}

/// フォームの中の欄に、送った値を入れる。
fn fill(section: &str, form: &Form) -> String {
    // 同じ名前のチェックボックスの値（カンマ区切りの欄には、チェックボックスにない値だけを戻す）
    let mut box_values: Vec<(String, String)> = Vec::new();
    for tag in tags(section, "<input") {
        if attr(tag, "type").as_deref() == Some("checkbox")
            && let (Some(n), Some(v)) = (attr(tag, "name"), attr(tag, "value"))
        {
            box_values.push((n, v));
        }
    }
    let mut out = String::with_capacity(section.len());
    let mut rest = section;
    while let Some(i) = next_field(rest) {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        if rest.starts_with("<select") {
            let Some(close) = rest.find("</select>") else {
                break;
            };
            let close = close + "</select>".len();
            out.push_str(&fill_select(&rest[..close], form));
            rest = &rest[close..];
        } else {
            let Some(gt) = rest.find('>') else {
                break;
            };
            out.push_str(&fill_input(&rest[..=gt], form, &box_values));
            rest = &rest[gt + 1..];
        }
    }
    out.push_str(rest);
    out
}

/// 次の `<input` か `<select` の位置。
fn next_field(s: &str) -> Option<usize> {
    match (s.find("<input"), s.find("<select")) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

fn fill_input(tag: &str, form: &Form, box_values: &[(String, String)]) -> String {
    let Some(name) = attr(tag, "name") else {
        return tag.to_string();
    };
    match attr(tag, "type").as_deref() {
        Some("hidden" | "submit" | "button") => tag.to_string(),
        Some("checkbox") => {
            let value = attr(tag, "value").unwrap_or_else(|| "on".into());
            let on = form.all(&name).iter().any(|v| esc(v) == value);
            let base = tag.replace(" checked", "");
            if on {
                // `>` の直前に足す
                format!("{} checked>", base.trim_end_matches('>'))
            } else {
                base
            }
        }
        _ => {
            // カンマ区切りの欄: 同じ名前のチェックボックスで選んだ値は除いて戻す
            let values: Vec<String> = form
                .all(&name)
                .into_iter()
                .map(esc)
                .filter(|v| !box_values.iter().any(|(n, bv)| *n == name && bv == v))
                .collect();
            set_value(tag, &values.join(", "))
        }
    }
}

fn fill_select(section: &str, form: &Form) -> String {
    let Some(name) = attr(section, "name") else {
        return section.to_string();
    };
    let Some(sent) = form.all(&name).first().map(|v| esc(v)) else {
        return section.to_string();
    };
    let base = section.replace(" selected", "");
    let key = format!("<option value=\"{sent}\"");
    match base.find(key.as_str()) {
        Some(i) => {
            let at = i + key.len();
            format!("{} selected{}", &base[..at], &base[at..])
        }
        None => section.to_string(),
    }
}

/// `<input …>` の `value` を置き換える（なければ足す）。
fn set_value(tag: &str, value: &str) -> String {
    if let Some(i) = tag.find(" value=\"")
        && let Some(len) = tag[i + 8..].find('"')
    {
        return format!("{} value=\"{value}\"{}", &tag[..i], &tag[i + 8 + len + 1..]);
    }
    match tag.strip_prefix("<input") {
        Some(rest) => format!("<input value=\"{value}\"{rest}"),
        None => tag.to_string(),
    }
}

/// `prefix` で始まるタグ（`>` まで）。
fn tags<'a>(s: &'a str, prefix: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(i) = rest.find(prefix) {
        rest = &rest[i..];
        let Some(gt) = rest.find('>') else { break };
        out.push(&rest[..=gt]);
        rest = &rest[gt + 1..];
    }
    out
}

/// タグの最初の属性 `key="…"` の値（エスケープしたまま）。
fn attr(tag: &str, key: &str) -> Option<String> {
    let head = tag.split('>').next()?;
    let pat = format!(" {key}=\"");
    let i = head.find(pat.as_str())? + pat.len();
    let len = head[i..].find('"')?;
    Some(head[i..i + len].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(pairs: &[(&str, &str)]) -> Form {
        let body: Vec<String> = pairs
            .iter()
            .map(|(k, v)| format!("{k}={}", v.replace(' ', "+")))
            .collect();
        Form::parse(body.join("&").as_bytes())
    }

    #[test]
    fn refills_inputs_checkboxes_and_selects() {
        let page = "<h2>x</h2><form method=\"post\" action=\"/t/a\">\
            <input name=\"since\" value=\"2025-01-01\" size=\"12\">\
            <input name=\"note\" size=\"5\">\
            <input type=\"checkbox\" name=\"assets\" value=\"BTC\" checked>\
            <input type=\"checkbox\" name=\"assets\" value=\"ETH\">\
            <input name=\"assets\" size=\"20\">\
            <input type=\"checkbox\" name=\"on\">\
            <select name=\"ex\"><option value=\"a\" selected>a</option><option value=\"b\">b</option></select>\
            <input type=\"hidden\" name=\"csrf\" value=\"k\"></form><p>after</p>";
        let f = form(&[
            ("since", ""),
            ("note", "a<b"),
            ("assets", "ETH"),
            ("assets", "XRP"),
            ("on", "on"),
            ("ex", "b"),
            ("csrf", "z"),
        ]);
        let out = refill(page, "/t/a", &f, "<p id=\"err\">e</p>").unwrap();
        assert!(
            out.starts_with("<h2>x</h2><p id=\"err\">e</p><form"),
            "{out}"
        );
        assert!(
            out.contains("<input name=\"since\" value=\"\" size=\"12\">"),
            "{out}"
        );
        assert!(
            out.contains("<input value=\"a&lt;b\" name=\"note\""),
            "{out}"
        );
        assert!(out.contains("value=\"BTC\">"), "{out}");
        assert!(out.contains("value=\"ETH\" checked>"), "{out}");
        assert!(
            out.contains("<input value=\"XRP\" name=\"assets\""),
            "{out}"
        );
        assert!(out.contains("name=\"on\" checked>"), "{out}");
        assert!(
            out.contains("<option value=\"a\">a</option><option value=\"b\" selected>"),
            "{out}"
        );
        assert!(out.contains("name=\"csrf\" value=\"k\""), "{out}");
        assert!(out.ends_with("</form><p>after</p>"), "{out}");
    }

    #[test]
    fn needs_exactly_one_form() {
        let one = "<form method=\"post\" action=\"/t/a\"></form>";
        let f = form(&[]);
        assert!(refill(one, "/t/b", &f, "").is_none());
        assert!(refill(&one.repeat(2), "/t/a", &f, "").is_none());
    }
}

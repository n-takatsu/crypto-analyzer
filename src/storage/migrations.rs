//! スキーマの移行（#28、docs/architecture.md §10.1）。
//!
//! - `schema.sql` は常に最新のスキーマ全体で、新しいデータベースはこれで作る。
//! - 既存のデータベースは、記録されたバージョンから順に移行 SQL を当てて最新にする。
//! - 移行は 1 つずつ 1 つのトランザクションで行い、`schema_version` への記録は最後に行う。
//!   失敗したらロールバックし、そのバージョンのまま止める（途中まで当たった状態を残さない）。
//! - 移行の前に、データベースのファイルを複製しておく（`Db::open`。失敗しても元に戻せるように）。

use rusqlite::Connection;

use crate::{Error, Result};

/// 移行 1 つ（`version` は当てた後のバージョン）。
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub version: i64,
    pub name: &'static str,
    pub sql: &'static str,
}

/// v1 から順の移行 SQL（`migrations/000N_*.sql`）。スキーマを変えたらここに足す（migrations/README.md）。
pub const MIGRATIONS: &[Migration] = &[];

/// 移行の起点（v1）の凍結した写し。移行のテストだけに使う。
#[cfg(test)]
pub const V1_SQL: &str = include_str!("../../migrations/0001_v1.sql");

/// 移行の後の形を確かめる処理。
pub type Verify = dyn Fn(&Connection) -> Result<()>;

/// `from` のデータベースに、それより新しい移行を順に当てる。当てた移行の数を返す。
///
/// `verify` は最後の移行の確定（COMMIT）の前に呼び、このコードが必要とする形になったかを確かめる。
/// 失敗したらその移行を確定しない（必要な列を消す移行などを、記録してから見つけることのないように）。
pub fn migrate(
    conn: &Connection,
    from: i64,
    migrations: &[Migration],
    verify: &Verify,
) -> Result<usize> {
    if !conn.is_autocommit() {
        // 呼び出し側のトランザクションの中では当てない（失敗時に他人のトランザクションを戻さないように）
        return Err(Error::Invalid(
            "トランザクションの中ではスキーマを移行できません".into(),
        ));
    }
    let pending: Vec<&Migration> = migrations.iter().filter(|m| m.version > from).collect();
    let mut applied = 0;
    let mut current = from;
    for (i, m) in pending.iter().enumerate() {
        if m.version != current + 1 {
            return Err(Error::Invalid(format!(
                "移行のバージョンが連続していません（v{current} の次が v{}）",
                m.version
            )));
        }
        let last = i + 1 == pending.len();
        apply_one(conn, m, last.then_some(verify))?;
        tracing::info!("スキーマを v{} に移行しました（{}）", m.version, m.name);
        current = m.version;
        applied += 1;
    }
    Ok(applied)
}

/// 移行 1 つを 1 つのトランザクションで当てる。外部キーの確認は、テーブルの作り直しに備えて
/// 移行の間だけ止め、確定の前に `foreign_key_check` で違反がないことを確かめる。
fn apply_one(conn: &Connection, m: &Migration, verify: Option<&Verify>) -> Result<()> {
    // PRAGMA foreign_keys はトランザクションの中では変えられないため、外で止める
    conn.pragma_update(None, "foreign_keys", "OFF")?;
    let result = (|| -> Result<()> {
        conn.execute_batch("BEGIN")?;
        conn.execute_batch(m.sql)?;
        let violations: i64 =
            conn.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })?;
        if violations > 0 {
            return Err(Error::Invalid(format!(
                "移行 v{}（{}）の後に外部キーの違反が {violations} 件あります",
                m.version, m.name
            )));
        }
        if let Some(verify) = verify {
            verify(conn)?;
        }
        conn.execute(
            "INSERT INTO schema_version (version, applied_at) VALUES (?1, ?2)",
            rusqlite::params![m.version, chrono::Utc::now().timestamp_millis()],
        )?;
        conn.execute_batch("COMMIT")?;
        Ok(())
    })();
    if result.is_err() && !conn.is_autocommit() {
        let _ = conn.execute_batch("ROLLBACK");
    }
    conn.pragma_update(None, "foreign_keys", "ON")?;
    result.map_err(|e| {
        Error::Invalid(format!(
            "スキーマの移行 v{}（{}）に失敗しました（データベースは v{} のままです）: {e}",
            m.version,
            m.name,
            m.version - 1
        ))
    })
}

/// テーブル・列・索引・ビューの形（比較用）。列は名前の順、ほかは名前の順に並べる。
/// テーブルごとに索引の一意性と構成列（UNIQUE 制約の自動索引を含む。名前には依らない）を、
/// ビューは定義（注釈と空白の違いを除く）を比べる。
#[cfg(test)]
pub fn shape(conn: &Connection) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT type, name, tbl_name FROM sqlite_master
         WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
    )?;
    let objs: Vec<(String, String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<std::result::Result<_, _>>()?;
    for (ty, name, tbl) in objs {
        match ty.as_str() {
            "table" => {
                let mut cols: Vec<String> = conn
                    .prepare(&format!("SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_info('{name}')"))?
                    .query_map([], |r| {
                        Ok(format!(
                            "{}:{}:{}:{:?}:{}",
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, i64>(4)?
                        ))
                    })?
                    .collect::<std::result::Result<_, _>>()?;
                cols.sort();
                out.push(format!("table {name} [{}]", cols.join(", ")));
                // 索引（UNIQUE・主キーの自動索引を含む）の一意性・由来・部分索引か・構成列
                let idx: Vec<(String, i64, String, i64)> = conn
                    .prepare(&format!(
                        "SELECT name, \"unique\", origin, partial FROM pragma_index_list('{name}')"
                    ))?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                    .collect::<std::result::Result<_, _>>()?;
                let mut keys = Vec::new();
                for (iname, unique, origin, partial) in idx {
                    keys.push(format!(
                        "unique={unique} origin={origin} partial={partial} ({})",
                        index_columns(conn, &iname)?.join(", ")
                    ));
                }
                keys.sort();
                out.push(format!("table {name} indexes [{}]", keys.join("; ")));
            }
            "index" => {
                let cols = index_columns(conn, &name)?;
                out.push(format!("index {name} on {tbl} ({})", cols.join(", ")));
            }
            other => {
                // ビュー・トリガーは定義を比べる（式の違いも見つける）
                let sql: Option<String> = conn.query_row(
                    "SELECT sql FROM sqlite_master WHERE type = ?1 AND name = ?2",
                    [other, name.as_str()],
                    |r| r.get(0),
                )?;
                out.push(format!(
                    "{other} {name}: {}",
                    normalize_sql(sql.as_deref().unwrap_or(""))
                ));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
fn index_columns(conn: &Connection, index: &str) -> Result<Vec<String>> {
    let cols = conn
        .prepare(&format!(
            "SELECT name FROM pragma_index_info('{index}') ORDER BY seqno"
        ))?
        .query_map([], |r| {
            r.get::<_, Option<String>>(0).map(|n| n.unwrap_or_default())
        })?
        .collect::<std::result::Result<_, _>>()?;
    Ok(cols)
}

/// 定義の SQL から注釈（`--` から行末、`/* */`）を除き、空白をまとめ、`IF NOT EXISTS` の有無をそろえる。
#[cfg(test)]
fn normalize_sql(sql: &str) -> String {
    scan_sql(sql).0.replace(" IF NOT EXISTS", "")
}

/// 定義の SQL に現れる文字列の定数（`'...'`）を、現れた順に返す。
#[cfg(test)]
pub fn sql_literals(sql: &str) -> Vec<String> {
    scan_sql(sql).1
}

/// SQL を読み、注釈を除いて空白をまとめた文と、文字列の定数を返す。
/// 引用符（`'...'`・`"..."`・`` `...` ``、`''` などの重ねた引用符を含む）と角括弧の識別子（`[...]`）の中は、
/// 注釈の記号も空白もそのまま扱う。
#[cfg(test)]
fn scan_sql(sql: &str) -> (String, Vec<String>) {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = String::new();
    let mut lits = Vec::new();
    let mut space = false;
    let mut i = 0;
    let push_space = |out: &mut String, space: &mut bool| {
        if *space && !out.is_empty() {
            out.push(' ');
        }
        *space = false;
    };
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '-' && next == Some('-') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            space = true;
        } else if c == '/' && next == Some('*') {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
            space = true;
        } else if matches!(c, '\'' | '"' | '`' | '[') {
            push_space(&mut out, &mut space);
            // 角括弧の識別子は `]` で閉じ、重ねた記号の扱いはない
            let close = if c == '[' { ']' } else { c };
            let mut j = i + 1;
            let mut body = String::new();
            while j < chars.len() {
                if chars[j] == close {
                    if c != '[' && chars.get(j + 1) == Some(&close) {
                        body.push(close);
                        j += 2;
                        continue;
                    }
                    break;
                }
                body.push(chars[j]);
                j += 1;
            }
            out.extend(&chars[i..(j + 1).min(chars.len())]);
            if c == '\'' {
                lits.push(body);
            }
            i = j + 1;
        } else if c.is_whitespace() {
            space = true;
            i += 1;
        } else {
            push_space(&mut out, &mut space);
            out.push(c);
            i += 1;
        }
    }
    (out, lits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_sql_keeps_comment_marks_inside_quotes() {
        assert_eq!(
            normalize_sql("SELECT '--' AS t, 1 AS r -- 注釈\n FROM x /* c */"),
            "SELECT '--' AS t, 1 AS r FROM x"
        );
        // 引用符・角括弧の中の `--` の後ろにある、値だけの違いを見逃さない
        for q in ["'--'", "\"x--y\"", "`x--y`", "[x--y]"] {
            let a = normalize_sql(&format!("SELECT 1 AS {q}, 1 AS r FROM x"));
            let b = normalize_sql(&format!("SELECT 1 AS {q}, 2 AS r FROM x"));
            assert_ne!(a, b, "{q}");
            assert!(a.ends_with("1 AS r FROM x"), "{a}");
        }
        assert_eq!(
            normalize_sql("SELECT [a]]b] -- c\n, 1"),
            "SELECT [a]]b] , 1",
            "角括弧は最初の ] で閉じる"
        );
        assert_eq!(
            sql_literals("SELECT 'it''s', '--', \"a--b\" -- 'x'"),
            vec!["it's".to_string(), "--".to_string()]
        );
        // 引用符の中の空白はまとめない
        assert_ne!(
            normalize_sql("SELECT 'a  b'"),
            normalize_sql("SELECT 'a b'")
        );
    }
}

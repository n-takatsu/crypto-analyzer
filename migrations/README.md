# スキーマの移行（#28）

- `schema.sql`（リポジトリの直下）は常に最新のスキーマ全体。新しいデータベースはこれで作る。
- 既存のデータベースは、記録されたバージョン（`schema_version`）から順に、ここの移行 SQL を当てて最新にする。
- `0001_v1.sql` は移行の起点（v1）の凍結した写し。変更しない。

## スキーマを変えるとき

1. `schema.sql` を変更し、末尾の `schema_version` に記録するバージョンを 1 つ上げる。
2. 同じ変更を、既存のデータベースに当てる移行 SQL として `000N_<内容>.sql` に書く（N は新しいバージョン）。
   - `BEGIN` / `COMMIT` / `schema_version` への記録は書かない（適用する側が行う）。
   - 列の追加は `ALTER TABLE ... ADD COLUMN`。制約の変更などテーブルの作り直しが要る場合は、
     新しいテーブルを作って行を移し、古いテーブルを消して名前を変える（外部キーは適用する側が一時的に止める）。
   - ビューを変える場合は `DROP VIEW` してから作り直す。
3. `src/storage/migrations.rs` の `MIGRATIONS` に追加し、`src/storage/mod.rs` の `SCHEMA_VERSION` を上げる。
4. `cargo test` で、v1 ＋ 移行 SQL の結果が `schema.sql` と一致することを確かめる（`schema_sql_matches_v1_plus_migrations`）。
   列・索引・UNIQUE 制約（照合順序を含む）・外部キー・ビューの定義・定義中の文字列の定数を比べる。CHECK の式そのもの（文字列の定数以外）と列の並び順は比べないので、目でも確かめる。
5. 必要な形の確認（`src/storage/mod.rs` の `verify_tables`）に、新しく必要になった列・テーブルを足す。

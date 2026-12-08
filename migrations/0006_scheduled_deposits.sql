-- v6: 日付と額を指定した入金の予定（#109）。
-- 実行の記録に入金の予定を残し（同じ条件の実行の判定に使う）、入金の行が積立の期間ごとのものか、
-- 予定のものかを分ける（既存の行はすべて積立の期間ごとのもの）。

ALTER TABLE runs ADD COLUMN deposits_json TEXT;

ALTER TABLE deposits ADD COLUMN kind TEXT NOT NULL DEFAULT 'periodic'
    CHECK (kind IN ('periodic', 'scheduled'));

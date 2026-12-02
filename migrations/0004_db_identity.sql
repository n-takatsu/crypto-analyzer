-- v4: データベースの識別子（#42）。作成時（移行時）に一度だけ決める、ランダムな値。
-- 状態ファイル（paper --state-file）と写しの隣の <写し>.state に一緒に記録し、別のデータベースとの
-- 組み合わせを見つける。写し（VACUUM INTO）と復元したデータベースは、元と同じ識別子を持つ
-- （同じデータベースの別の時点として扱う）。--keep で古い写しを消す対象も、この識別子で決める。
CREATE TABLE IF NOT EXISTS db_identity (
    singleton       INTEGER PRIMARY KEY CHECK (singleton = 1), -- 1 行だけ
    db_id           TEXT NOT NULL,              -- 32 桁の 16 進数
    created_at      INTEGER NOT NULL            -- 決めた時刻（UTC ms）
);
INSERT OR IGNORE INTO db_identity (singleton, db_id, created_at)
VALUES (1, lower(hex(randomblob(16))), CAST(strftime('%s', 'now') AS INTEGER) * 1000);

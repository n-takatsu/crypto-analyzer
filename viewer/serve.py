#!/usr/bin/env python3
"""crypto-analyzer の記録を Datasette で見るための起動スクリプト（#16）。

- 待ち受けは 127.0.0.1 だけ（ネットワークに公開しない）。別の PC からは SSH のポート転送で見る。
- データベースは Datasette の読み取り専用の接続で読む（書き込みの API は使わない）。デモ（paper）の
  実行中でも読める（データベースは WAL モード）。`--immutable` は使わない（書き込み中の DB には使えない）。
- 画面のクエリは viewer/queries/*.sql から作る。各ファイルの先頭の `-- title:` と `-- description:` が
  表題と説明になる。クエリは起動のたびに読み直すので、ファイルを足せば次の起動から画面に出る。

使い方:
    python3 viewer/serve.py --db data/crypto-analyzer.db [--port 8001]
"""

import argparse
import json
import os
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
QUERIES = HERE / "queries"
HOST = "127.0.0.1"


def load_queries() -> dict:
    """viewer/queries/*.sql を Datasette の保存したクエリ（canned queries）にする。"""
    queries = {}
    for path in sorted(QUERIES.glob("*.sql")):
        title = description = None
        body = []
        for line in path.read_text(encoding="utf-8").splitlines():
            if line.startswith("-- title:"):
                title = line[len("-- title:"):].strip()
            elif line.startswith("-- description:"):
                description = line[len("-- description:"):].strip()
            else:
                body.append(line)
        sql = "\n".join(body).strip()
        if not sql:
            continue
        # 名前は先頭の番号を除いたファイル名（例: 02_equity.sql → equity）
        name = path.stem.split("_", 1)[-1]
        queries[name] = {"sql": sql, "title": title or name}
        if description:
            queries[name]["description"] = description
    return queries


def metadata(db: Path) -> dict:
    return {
        "title": "crypto-analyzer の記録",
        "description": (
            "バックテスト・デモの記録を読み取り専用で表示します。投資助言ではありません。"
            "時刻（*_jst）は JST、金額は円です。"
        ),
        "databases": {
            # Datasette はファイル名（拡張子なし）をデータベースの名前にする
            db.stem: {"queries": load_queries()},
        },
    }


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--db", required=True, type=Path, help="crypto-analyzer のデータベース（例: data/crypto-analyzer.db）")
    ap.add_argument("--port", type=int, default=8001, help="待ち受けるポート（127.0.0.1 だけ。既定 8001）")
    args = ap.parse_args()

    db = args.db.resolve()
    if not db.is_file():
        # 無いファイルを作らない（Datasette は無い名前を新しいデータベースとして作りうる）
        print(f"データベース {db} がありません（先に crypto-analyzer db init などで作ってください）", file=sys.stderr)
        return 2

    meta = tempfile.NamedTemporaryFile("w", suffix=".json", prefix="crypto-analyzer-viewer-", delete=False, encoding="utf-8")
    with meta:
        json.dump(metadata(db), meta, ensure_ascii=False)

    cmd = [
        sys.executable, "-m", "datasette", "serve", str(db),
        "--host", HOST,
        "--port", str(args.port),
        "--metadata", meta.name,
        # データベースのファイルを丸ごと落とせるようにしない（大きく、閲覧には要らない）
        "--setting", "allow_download", "off",
        # 重いクエリでデモの書き込みを待たせ続けないよう、1 回のクエリの時間を区切る
        "--setting", "sql_time_limit_ms", "5000",
        "--setting", "default_page_size", "200",
        "--setting", "max_returned_rows", "100000",
        "--setting", "suggest_facets", "off",
    ]
    print(f"http://{HOST}:{args.port}/ で開きます（Ctrl+C で止める）", file=sys.stderr)
    os.execv(sys.executable, cmd)


if __name__ == "__main__":
    sys.exit(main())

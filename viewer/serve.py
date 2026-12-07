#!/usr/bin/env python3
"""crypto-analyzer の記録を Datasette で見るための起動スクリプト（#16）。

- 待ち受けは 127.0.0.1 だけ（ネットワークに公開しない）。別の PC からは SSH のポート転送で見る。
- データベースは Datasette の読み取り専用の接続で読む（書き込みの API は使わない）。デモ（paper）の
  実行中でも読める（データベースは WAL モード）。`--immutable` は使わない（書き込み中の DB には使えない）。
- 起動している間は、データベースのロック（`<DB>.lock`）を共有で持つ。デモなどと同じロックで、
  `db restore` はこれを占有で取るので、閲覧ツールが動いている間は復元が「使用中」で止まり、
  復元の最中には閲覧ツールが起動しない（読みかけのデータベースを置き換えない）。
- 閲覧専用のアカウント（データの置き場を読み取りだけにする、#43）でも動かせる。ロックのファイルは
  書き込めなければ読み取りだけで開いて共有のロックを持ち、データベースは読み取りだけで開く
  （WAL の -wal・-shm は crypto-analyzer が作って残すので、閲覧側は作らずに読める）。
- 前回の復元（`db restore`）が途中で止まっている（`<DB>.restore-pending` の印が残っている）間は
  起動しない（置き換えの途中のデータベースを読まない、#34）。
- ほかの人もログインするマシンでは、そのマシンの利用者なら誰でも画面から記録を読める
  （閲覧側にログインの仕組みはない）。一人で使うマシンで動かす。
- 画面のクエリは viewer/queries/*.sql から作る。各ファイルの先頭の `-- title:` と `-- description:` が
  表題と説明になる。クエリは起動のたびに読み直すので、ファイルを足せば次の起動から画面に出る。

使い方:
    python3 viewer/serve.py --db data/crypto-analyzer.db [--port 8001]
"""

import argparse
import errno
import sqlite3
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

if os.name == "nt":
    import ctypes
    import msvcrt
    from ctypes import wintypes
else:
    import fcntl

HERE = Path(__file__).resolve().parent
QUERIES = HERE / "queries"
HOST = "127.0.0.1"
# 画面のクエリが前提にするスキーマのバージョン（v2 で v_run_summary・v_daily_pnl に入金の列を足した、#36）
MIN_SCHEMA_VERSION = 2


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
        # SQL は既定で隠す（画面の「show」で出せる）。結果の表とグラフを先に見せる
        queries[name] = {"sql": sql, "title": title or name, "hide_sql": True}
        if description:
            queries[name]["description"] = description
    return queries


def hold_db_lock(db: Path):
    """データベースのロック（`<DB>.lock`）を共有で取り、取った記述子を返す。復元の最中（占有で
    持たれている）なら None。

    crypto-analyzer（Rust の `File::try_lock_shared`）と同じく、Unix では flock、Windows では
    LockFileEx で取る。`db` は正規化した場所（シンボリックリンクをたどった実体）を渡す。Unix では
    記述子を Datasette に引き継ぐ（exec の後も閉じない）。Windows では Datasette を子プロセスで
    動かし、このプロセスが終わるまで持つ。どちらも、閲覧ツールが終わるまでロックを持ち続ける。

    閲覧専用のアカウント（データの置き場に書き込めない、#43）でも取れるよう、書き込みで開けなければ
    読み取りだけで開く（flock は読み取りだけで開いたファイルでも取れる）。そのアカウントはロックの
    ファイルを作れないので、crypto-analyzer で一度データベースを開いて作っておく。
    """
    path = os.fsencode(db) + b".lock"
    try:
        fd = os.open(path, os.O_RDWR | os.O_CREAT, 0o640)
    except OSError as e:
        # 権限がない（EACCES・EPERM）だけでなく、読み取りだけのマウント（EROFS）でも読み取りだけで開く
        if e.errno not in (errno.EACCES, errno.EPERM, errno.EROFS):
            raise
        fd = os.open(path, os.O_RDONLY)
    try:
        if not lock_shared_nb(fd):
            os.close(fd)
            return None
    except BaseException:
        os.close(fd)
        raise
    if os.name != "nt":
        os.set_inheritable(fd, True)
    return fd


def lock_shared_nb(fd: int) -> bool:
    """共有のロックを待たずに取る。ほかが占有で持っていれば False。"""
    if os.name != "nt":
        try:
            fcntl.flock(fd, fcntl.LOCK_SH | fcntl.LOCK_NB)
        except BlockingIOError:
            return False
        return True
    # Rust の Windows 版と同じく、先頭から全範囲を LockFileEx で取る（占有と共有の組み合わせが同じに働く）
    LOCKFILE_FAIL_IMMEDIATELY = 0x1
    ERROR_LOCK_VIOLATION = 33
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    lock_file_ex = kernel32.LockFileEx
    lock_file_ex.argtypes = [
        wintypes.HANDLE, wintypes.DWORD, wintypes.DWORD, wintypes.DWORD, wintypes.DWORD,
        ctypes.c_void_p,
    ]
    lock_file_ex.restype = wintypes.BOOL

    class Overlapped(ctypes.Structure):
        _fields_ = [
            ("Internal", ctypes.c_void_p),
            ("InternalHigh", ctypes.c_void_p),
            ("Offset", wintypes.DWORD),
            ("OffsetHigh", wintypes.DWORD),
            ("hEvent", wintypes.HANDLE),
        ]

    ov = Overlapped()
    handle = msvcrt.get_osfhandle(fd)
    if lock_file_ex(handle, LOCKFILE_FAIL_IMMEDIATELY, 0, 0xFFFFFFFF, 0xFFFFFFFF, ctypes.byref(ov)):
        return True
    err = ctypes.get_last_error()
    if err == ERROR_LOCK_VIOLATION:
        return False
    raise ctypes.WinError(err)


def schema_version(db: Path):
    """データベースに記録されたスキーマのバージョン（読み取り専用で開く。表がなければ None）。
    開けない・読めないときは sqlite3.Error をそのまま投げる。"""
    conn = sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)
    try:
        exists = conn.execute(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'schema_version'"
        ).fetchone()[0]
        if not exists:
            return None
        return conn.execute("SELECT MAX(version) FROM schema_version").fetchone()[0]
    finally:
        conn.close()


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


def pending_restore(db: Path):
    """前回の復元が途中で止まっていれば、その印（`<DB>.restore-pending`）の場所を返す（#34）。"""
    marker = Path(os.fsdecode(os.fsencode(db) + b".restore-pending"))
    return marker if marker.exists() else None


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
    try:
        locked = hold_db_lock(db)
    except OSError as e:
        print(
            f"データベースのロック {os.fsdecode(os.fsencode(db) + b'.lock')} を開けません（{e.strerror}）。"
            "閲覧ツールのアカウントがロックのファイルを読めるか確かめてください。"
            "ファイルがなければ crypto-analyzer で一度データベースを開くと作られます（docs/viewer.md の「閲覧専用のアカウントで動かす」）",
            file=sys.stderr,
        )
        return 6
    if locked is None:
        print(f"データベース {db} を復元中のため開けません（復元が終わってから起動してください）", file=sys.stderr)
        return 3
    marker = pending_restore(db)
    if marker is not None:
        print(
            f"前回の復元（db restore）が途中で止まっています（印: {marker}）。"
            "crypto-analyzer で復元をやり直すか、docs/operations.md の「復元が途中で止まったとき」の手順で確かめて印を消してから起動してください",
            file=sys.stderr,
        )
        return 5
    try:
        version = schema_version(db)
    except sqlite3.Error as e:
        # 閲覧専用のアカウント（データの置き場に書き込めない）では、WAL の -wal・-shm がないと読めない
        # （作れないため）。この版以降の crypto-analyzer は閉じても残すので、一度開けば読めるようになる（#43）
        print(
            f"データベース {db} を読めません（{e}）。閲覧専用のアカウントで動かしている場合は、"
            f"{db.name}-wal・{db.name}-shm があり、閲覧ツールのアカウントが読めるか確かめてください。"
            "なければ、この版以降の crypto-analyzer でデータベースを一度開く（デモを起動する、db init など）と作られて残ります",
            file=sys.stderr,
        )
        return 7
    if version is None or version < MIN_SCHEMA_VERSION:
        # 移行前のデータベースでは、画面のクエリが新しい列を見つけられない。書き込む移行は閲覧ツールでは行わない
        print(
            f"データベース {db} のスキーマ（v{version}）が古いため開けません。"
            f"crypto-analyzer で一度開いて v{MIN_SCHEMA_VERSION} 以上に移行してから起動してください",
            file=sys.stderr,
        )
        return 4

    meta = tempfile.NamedTemporaryFile("w", suffix=".json", prefix="crypto-analyzer-viewer-", delete=False, encoding="utf-8")
    with meta:
        # ASCII だけで書く（Datasette は既定の文字コードで読むので、Windows の cp932 でも読めるように）
        json.dump(metadata(db), meta, ensure_ascii=True)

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
    if os.name != "nt":
        os.execv(sys.executable, cmd)
    # Windows の execv は新しいプロセスを作ってこのプロセスを終える（ロックが外れる）ので、
    # 子プロセスで動かし、終わるまでロックを持って待つ。Ctrl+C は子にも届くので、子の終わりを待つ
    with subprocess.Popen(cmd) as proc:
        while True:
            try:
                return proc.wait()
            except KeyboardInterrupt:
                continue


if __name__ == "__main__":
    sys.exit(main())

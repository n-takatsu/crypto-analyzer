# 記録を見る（Datasette）

[Datasette](https://datasette.io/) で、記録をブラウザから表や SQL・グラフで見る手順です。

- [閲覧ツールの性質](#閲覧ツールの性質)
- [入れる・起動する](#入れる起動する)
- [画面](#画面)
- [別の PC から見る](#別の-pc-から見る)
- [閲覧専用のアカウントで動かす](#閲覧専用のアカウントで動かす)

## 閲覧ツールの性質

閲覧は取引プロセスとは別のプロセスで、必要なときだけ起動します。

- `127.0.0.1` だけで待ち受けます。ネットワークには公開しません。
- データベースは読み取り専用で開きます。SELECT 以外の SQL は受け付けず、DB ファイルのダウンロードもできません。
- デモの実行中に開いても、デモの書き込みを妨げません（WAL のため）。
- 閲覧ツールはデモなどと同じデータベースのロックを持ちます。動いている間は `db restore` が「使用中」で止まるので、復元するときは閲覧ツールも止めてください。復元の最中は閲覧ツールが起動しません。
- 画面のクエリはスキーマ v2 以上を前提にします。古いデータベースでは起動しないので（終了コード 4）、先に `crypto-analyzer` で一度開いて移行してください（移行前の複製を作ってから移行します）。ただし、移行の起点（#17 の時点の v1）より古いデータベース（v0 や #17 より前の v1）は移行できず、作り直しを求めるエラーになります。その場合はデータベースを作り直してください。
- 閲覧ツールにはログインの仕組みがありません。`127.0.0.1` に届くそのマシンの利用者（と SSH でポート転送できる人）なら、DB ファイルを読む権限がなくても画面から記録を読めます。ほかの人もログインするマシンでは動かさないでください。

## 入れる・起動する

### 入れる（初回だけ）

Python 3.11 以上が要ります。`python3` が古い場合は、`python3.11` などで venv を作ります。

```bash
python3 -m venv viewer/.venv
viewer/.venv/bin/pip install -r viewer/requirements.txt
```

### 起動する

起動したら、ブラウザで `http://127.0.0.1:8001/` を開きます。`Ctrl+C` で止めます。

```bash
viewer/.venv/bin/python viewer/serve.py --db data/crypto-analyzer.db
```

### Windows（PowerShell）

venv の中のプログラムは `viewer\.venv\Scripts\` にあります。リポジトリのフォルダで実行します。

```powershell
python -m venv viewer\.venv
viewer\.venv\Scripts\pip install -r viewer\requirements.txt
viewer\.venv\Scripts\python viewer\serve.py --db data\crypto-analyzer.db
```

Windows では、`serve.py` が Datasette を子のプロセスで動かし、終わるまでデータベースのロックを持って待ちます（`Ctrl+C` で両方止まります）。

## 画面

画面のクエリは `viewer/queries/*.sql` にあります。データベースの名前のページの「Queries」から開きます。クエリの SQL は既定で隠しています（画面の「show」で出せます）。操作画面の結果ページの「閲覧ツールで見る」は、比較基準との推移をグラフの設定（横軸は時刻、系列で色分け）付きで開きます。

| 画面 | 内容 |
|---|---|
| 実行の一覧と要約 | 状態・戦略・最終評価額・損益・損益率・最大ドローダウン・手数料（`v_run_summary`）。入金のある実行の損益率・最大ドローダウンは、入金を除く時間加重の指数で求める（損益率は `report` と同じ）。最大ドローダウンは最初の記録からの下落で、元手からの下落（初回の売買コストなど）は含まないため、`report`（元手が起点）と異なることがある |
| 評価額の推移 | 合計・取引所内・移送済み BTC・入金の累計・含み損益 |
| 比較基準との推移・比較基準との差（最終） | `v_vs_benchmark`・`v_benchmark_final`。推移は期間を約 50 点に間引き、金額を円の整数に丸める（最初と最後の時点は必ず含む。間引かない全部の記録は `v_vs_benchmark` の表で見られる） |
| 日次損益・手数料・滑りの内訳 | 日次損益は入金を除く。手数料は `v_fee_summary` |
| 判断の記録・見送り・動けなかった判断の回数 | `decisions`（`action` で `blocked`・`skipped_*` などに絞れる） |
| 注文と約定 | `orders`・`fills` |
| 利回りサービスと移送の記録 | `yield_events`・`transfers` |
| 年別の実現損益と所得（移動平均法） | `v_tax_yearly_moving_avg`（総平均法は `report --total-average`） |
| 市場イベントの切り分け | `v_event_pnl_split`（日次損益は入金を除く） |
| デモの状態（再開・中断） | 状態の写しの時刻・再開の回数・中断した区間 |
| デモの板（半スプレッド・滑り） | `book-stats` 相当。取引所・ペア・金額（円）を指定 |

グラフは、表の上の「Show charting options」で列を選んで描きます。グラフの設定は URL の `#` 以降に残るので、よく見るグラフはブックマークしておけます。たとえば実行 3 の比較基準との推移なら、次の URL です。

```text
http://127.0.0.1:8001/crypto-analyzer/vs_benchmark?run_id=3#g.mark=line&g.x_column=jst_time&g.x_type=temporal&g.y_column=value_jpy&g.y_type=quantitative&g.color_column=series
```

## 別の PC から見る

デモを Linux のミニ PC などで動かし、普段使いの Windows の PC のブラウザから見る場合の手順です。

閲覧ツールはミニ PC の上で「[入れる・起動する](#入れる起動する)」の手順のとおり起動します（`127.0.0.1` のまま）。Windows からは SSH のポート転送でつなぎます。ポートをネットワークに開けることはしません。

1. ミニ PC で SSH サーバーを動かします（例: `sudo apt install openssh-server`）。
2. Windows で鍵を作り、公開鍵をミニ PC に登録します（Windows 10 以降は OpenSSH が標準で入っています。PowerShell で実行します）。

   ```powershell
   ssh-keygen -t ed25519
   type $env:USERPROFILE\.ssh\id_ed25519.pub | ssh <ユーザー>@<ミニPC> "mkdir -p ~/.ssh && cat >> ~/.ssh/authorized_keys"
   ```

3. ポート転送をつないだまま、Windows のブラウザで `http://localhost:8001/` を開きます。

   ```powershell
   ssh -N -L 8001:127.0.0.1:8001 <ユーザー>@<ミニPC>
   ```

- 家の外から見るときも、ルーターのポートは開けません。VPN（Tailscale など）でミニ PC につないでから、同じポート転送を使います。
- 閲覧ツールを常駐させたい場合は、`deploy/systemd/crypto-analyzer-viewer.service` を使います。この場合も待ち受けは `127.0.0.1` だけです。ユニットの例は、[閲覧専用のアカウントで動かす](#閲覧専用のアカウントで動かす)のアカウントで動かします。復元の最中に起動しようとして止まった場合（終了コード 3）、スキーマが古く止まった場合（終了コード 4）、ロックのファイルを読めない場合（終了コード 6）は自動では再起動しないので、復元・移行・権限を確かめてから `sudo systemctl start crypto-analyzer-viewer` で起動します。データベースの `-wal`・`-shm` がまだない場合（終了コード 7）は、デモなどが一度データベースを開けば読めるようになるので、再起動して待ちます。

## 閲覧専用のアカウントで動かす

閲覧ツールを取引（デモ）と同じアカウントで動かすと、閲覧ツールに問題があったときにデータベースを書き換えられます。常駐させる場合は、閲覧専用のアカウントに分け、データの置き場を読み取りだけにします。

- 閲覧専用のアカウントは、データの置き場のグループ（例: `crypto-view`）に入れ、ファイルを読むことだけを許します。データの置き場とファイルに書き込めないので、データベース・`-wal`・`-shm`・ロックのファイルを書き換えたり、消したり、名前を変えたりできません。
- WAL モードのデータベースを読むには `-wal`・`-shm` が要ります。閲覧専用のアカウントはこれらを作れないので、crypto-analyzer が作って残します（この版以降は、最後に閉じても消しません）。閲覧ツールは `-shm` を書けなくても読めます（Python の SQLite 3.22 以上。`python3 -c "import sqlite3; print(sqlite3.sqlite_version)"` で確かめます）。
- 閲覧ツールは、データベースのロック（`<DB>.lock`）を読み取りだけで開いて共有で持ちます。グループの人はロックを持てるので、復元やデモの開始を待たせることはできます（データベースは書き換えられません）。

### 用意する

取引のアカウントを `crypto`、置き場を `/opt/crypto-analyzer/data` とした例です。デモ・閲覧ツールを止めてから行います。

#### 1. 閲覧用のグループとアカウントを作る

```bash
sudo groupadd --system crypto-view
sudo useradd --system --gid crypto-view --no-create-home --shell /usr/sbin/nologin crypto-viewer
```

#### 2. データの置き場を閲覧用のグループにする

- 置き場の持ち主は取引のアカウント、グループは閲覧用にします。setgid（`2750` の `2`）で、新しいファイルも同じグループになります。
- 置き場の親 `/opt/crypto-analyzer` は root のもので、取引のアカウントが書き込めないようにしておきます。

```bash
sudo chgrp crypto-view /opt/crypto-analyzer/data
sudo chmod 2750 /opt/crypto-analyzer/data
```

#### 3. 取引のアカウントも閲覧のグループに入れる

自分のファイルのグループを `crypto-view` に変えられるようにするためです。

```bash
sudo usermod -aG crypto-view crypto
```

#### 4. 今あるデータベースをグループに読ませる

- データベースとその `-wal`・`-shm`・ロックだけ、グループに読み取りを許します（ほかのファイルは変えません）。
- root ではなく取引のアカウントで行います。置き場は取引のアカウントが書けるので、root で行うと、シンボリックリンクに置き換えられたファイルの先（root のファイルなど）の権限まで変えてしまいます。取引のアカウントは自分のファイルしか変えられないので、そうしたリンクの先は変わりません（エラーになります）。

```bash
sudo -u crypto sh -c 'cd /opt/crypto-analyzer/data && for f in crypto-analyzer.db crypto-analyzer.db-wal crypto-analyzer.db-shm crypto-analyzer.db.lock; do [ -e "$f" ] && chgrp crypto-view "$f" && chmod 640 "$f"; done'
```

#### 5. 閲覧ツールを閲覧専用のアカウントに読ませる

`viewer/` と `viewer/.venv` を、閲覧専用のアカウントが読めるようにします（書き込みは許しません）。

```bash
sudo chmod -R o+rX /opt/crypto-analyzer/viewer
```

### 権限についての注意

- デモ・バックアップのユニットの例は `UMask=0027` で動き、新しく作るファイルをグループに読み取りだけ許します。手で crypto-analyzer を動かすときも、取引のアカウントで `umask 027` にしてから動かします（`sudo -u crypto sh -c 'umask 027; ...'`）。root など別のアカウントで動かすと、閲覧専用のアカウントが読めないファイルができることがあります。
- 前の版から上げた場合、`<DB>.lock` が持ち主だけ（0600）の権限で残っていれば、手順 4 の `chmod` でグループが読めるようにします。`-wal`・`-shm` がなければ、この版でデモを起動する（または `db init` などでデータベースを一度開く）と作られて残ります。
- グループに読み取りを許すのは、データベースとその `-wal`・`-shm`・`<DB>.lock` だけです。実行のロック・状態ファイルのロックは持ち主だけの権限で作ります（グループの人がロックを取って、デモの開始や再開を妨げないように）。
- `db restore` は、今のデータベースのグループの読み取りの権限を、復元したデータベースに引き継ぎます（グループが同じときだけ）。復元の後も、閲覧ツールはそのまま読めます。置き換える前のデータベースを残した組（`<DB>.before-restore-<時刻>.bak` と `.bak-wal`・`.bak-shm`・`.bak-journal`）は、復元を終えると持ち主だけが読める権限にします（閲覧のグループが、もう画面に出ない記録を読み続けないように）。権限を変えられなかったファイルがあれば、復元は終えたうえで、そのファイルと直し方（`chmod 600`）を表示します。残した組で手で元に戻したときは、戻したデータベースと `-wal`・`-shm` を手順 4 の `sudo -u crypto sh -c '...'` でグループが読めるようにしてください。やり直しで復元を終えたときは、前の（途中で止まった）復元が残した組も持ち主だけの権限にします。初めての復元（今のデータベースがない）では、置き場が setgid ならそのグループに読ませます。グループが違うなどで持ち主だけの権限になったデータベースは、閲覧ツールが終了コード 7 で止まります。手順 4 の `sudo -u crypto sh -c '...'` で直してください（復元をやり直しても権限は変わりません）。

### 確かめる

デモを動かしたまま確かめます。

#### 1. 閲覧のアカウントから書き込めないこと

置き場とデータベース・その隣のファイルに書き込めないことを確かめます。何も表示されなければ大丈夫です。消せるかどうかを、実際に消して試すことはしません。

```bash
sudo -u crypto-viewer sh -c 'cd /opt/crypto-analyzer/data && for f in . crypto-analyzer.db*; do [ -w "$f" ] && echo "書き込める: $f"; done'
```

#### 2. 読み取りだけで記録を読めること

閲覧のアカウントで記録を読めて、書き込みは `readonly` で断られることを確かめます。

```bash
sudo -u crypto-viewer /opt/crypto-analyzer/viewer/.venv/bin/python -c '
import sqlite3
c = sqlite3.connect("file:/opt/crypto-analyzer/data/crypto-analyzer.db?mode=ro", uri=True)
print("判断の記録:", c.execute("SELECT COUNT(*) FROM decisions").fetchone()[0])
try:
    c.execute("CREATE TABLE x(a)")
except sqlite3.OperationalError as e:
    print("書き込み:", e)
'
```

#### 3. 画面の件数が増えること

閲覧ツールを起動し、デモの判断が増えるにつれて、画面の件数も増えることを確かめます。

```bash
sudo systemctl start crypto-analyzer-viewer
curl -s 'http://127.0.0.1:8001/crypto-analyzer.json?sql=select+count(*)+n+from+decisions&_shape=array'
```

#### 4. デモを止めても読めること

デモを止めても、閲覧ツールは読めます（`-wal`・`-shm` が残るため）。デモを起動し直すと、また件数が増えます。

```bash
sudo systemctl stop crypto-analyzer-paper
curl -s 'http://127.0.0.1:8001/crypto-analyzer.json?sql=select+count(*)+n+from+decisions&_shape=array'
sudo systemctl start crypto-analyzer-paper
```

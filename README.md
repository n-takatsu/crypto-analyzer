# crypto-analyzer

暗号資産の売買戦略を、実資金を使わずにバックテストとデモ運用で検証するツールです（Rust 製、bitbank・GMOコイン対応）。

「儲けるボット」ではなく「戦略を検証する道具」として作っています。
手数料・スプレッド・滑りを含めた損益を、常に「BTC を持ち続けた場合」と並べて記録します。

> **注意**: 本ツールは投資助言を目的としたものではありません。利用は自己責任でお願いします。

## 構成

- `schema.sql` — SQLite のテーブル・ビュー定義
- `docs/design.md` — 設計メモと決定事項
- `docs/architecture.md` — アーキテクチャ設計書（モジュール構成・trait・実行ループ）
- `src/` — 本体（実装中）

## 使い方

```bash
cargo build --release
```

```bash
# 1. データベースを作成
target/release/crypto-analyzer db init

# 2. 条件ファイルを用意して取り込む（ローソク足の取得より先に、取引所・銘柄の登録が要る）
#    ひな形をコピーし、「要確認」を公式情報で埋める。手数料は、まず現在の料率の 1 行だけでよい
#    （過去の改定は、検証する期間が決まってから、その期間の分だけ足す。手順 4 を参照）
cp examples/catalog.bitbank.template.toml catalog/bitbank.toml
target/release/crypto-analyzer catalog import catalog/bitbank.toml

# 3. ローソク足を取得（公開 API、キー不要）または CSV から取り込む。検証したい期間を決めて取得する
target/release/crypto-analyzer fetch --pair btc_jpy --interval 1day --from 2023-01-01 --to 2025-01-01
#    銘柄リスト main の ETH も判断の対象にするなら、eth_jpy も取得する（足のない銘柄は判断から外れる）
#    設定例の比較基準 hold:ETH・equal_weight:main も ETH の足を使う
target/release/crypto-analyzer fetch --pair eth_jpy --interval 1day --from 2023-01-01 --to 2025-01-01
target/release/crypto-analyzer import-csv --exchange bitbank --pair btc_jpy --interval 1day btc_jpy.csv

# 4. バックテストを実行
#    設定例をコピーし（*.local.toml は .gitignore 済み）、[run] の from / to を、ローソク足を取得した期間の中にする
#    その期間に有効な手数料が条件ファイルになければ「…時点で有効な手数料（fee_schedules）」が見つからないと止まる。
#    そのときは、止まった時点の料率と改定日を公式のお知らせで確かめて catalog/bitbank.toml に行を足し、取り込み直す
#    （行は新しい順に書き足してよく、effective_to は通常不要。取り込み直しても重複しない）
cp examples/run.hold_btc.example.toml run.local.toml
target/release/crypto-analyzer backtest --config run.local.toml

# 4'. モメンタム・ローテーションのパラメータ総当たり（設定例: examples/grid.momentum.example.toml）
target/release/crypto-analyzer grid --config grid.local.toml --out grid.csv

# 4''. 評価分析: 期間をずらしながら係数を選び、確認用の期間の成績を見る（設定例: examples/walk_forward.momentum.example.toml）
#      直近の期間で選んだ係数で、新しい実行設定ファイルを書き出せる（推定であり推奨ではない。動いているデモには反映しない）
target/release/crypto-analyzer evaluate --config wf.local.toml --out wf.csv --write-config run.proposed.local.toml

# 5. 結果を見る・CSV で出す
target/release/crypto-analyzer report --run 1 --total-average
target/release/crypto-analyzer export --run 1 --table equity_snapshots --out equity.csv

# 5'. 不要になった実行の記録を消して容量を管理する（ローソク足などの共有のデータは消さない）
#     一覧（親を持たない実行を、総当たり・評価分析の子の分を合算して並べる。子は --parent <ID> か --all）
target/release/crypto-analyzer runs list
#     消す対象を確かめる（--yes を付けるまで何も消さない）。親の実行を指定すると子の実行もまとめて消す
target/release/crypto-analyzer runs delete --run 12 --run 30
target/release/crypto-analyzer runs delete --mode backtest --status failed --started-before 2026-11-01
#     消して、容量を戻す（VACUUM。データベースを使うほかのプロセスがいれば消すだけにする）
target/release/crypto-analyzer runs delete --run 12 --run 30 --yes --vacuum
#     デモの実行は --include-paper、running の実行は --include-running を付けたときだけ消す
#     （別のプロセスで動いているデモと本番の実行は消さない。消したデモの実行 ID を書いた状態ファイルは消しておく）
#     --include-running は止まったまま running で残った実行の片付け用。動いているバックテストがないことを確かめてから使う
#     版を上げるときは、デモなどデータベースを使うプロセスを止めてから新しい版で起動し直す
#     容量だけを戻す（デモ・閲覧ツールなど、データベースを使うプロセスを止めてから。一時的にデータベースのファイルの最大 2 倍ほどの空き容量が要る）
target/release/crypto-analyzer db vacuum

# 6. 実行を並べて比較する（例: 利確分の移し先を外部ウォレットと貸出で変えた 2 回）
target/release/crypto-analyzer compare --run 1 --run 2 --haircut 0 --unprotected-haircut 1

#    最悪の場合を仮定した実行（[scenario]、設定例の末尾）と、シナリオのない実行を並べる（損失率は仮定の値）
target/release/crypto-analyzer compare --scenario-peers-of 1

# 7. 取引所だけを変えた実行を並べる（GMOコインの条件ファイル・ローソク足を用意してから）
cp examples/catalog.gmocoin.template.toml catalog/gmocoin.toml   # 「要確認」を記入してから取り込む
target/release/crypto-analyzer catalog import catalog/gmocoin.toml
target/release/crypto-analyzer fetch --exchange gmocoin --pair btc_jpy --interval 1day --from 2024-01-01 --to 2025-01-01
target/release/crypto-analyzer backtest --config examples/run.momentum.gmocoin.example.toml
target/release/crypto-analyzer compare --peers-of 1 --out compare.csv

# 8. デモ運用（実時間で判断し、公開 API の板で約定を模擬する。API キー不要、Ctrl+C で中断）
target/release/crypto-analyzer paper --config examples/run.hold_btc.example.toml
#    ログをファイルにも残す（logs/ は .gitignore 済み）。中断した実行は、同じ設定で同じ実行 ID のまま続けられる
target/release/crypto-analyzer --log-file logs/paper.log paper --config examples/run.hold_btc.example.toml
target/release/crypto-analyzer --log-file logs/paper.log paper --config examples/run.hold_btc.example.toml --resume <実行ID>
#    停電などで running のまま残った実行は、別のプロセスで動いていないことを確かめてから --force-running を付ける
#    中断中に積立の期間がいくつ始まっていても、再開時の入金・購入は 1 回分だけ（残りは見送り）。
#    プログラムの版や条件ファイル（手数料・銘柄リストなど）が元の実行と違えば、警告して再開の履歴に残す
#    ログファイルは追記するだけなので、長く動かす場合は logrotate などで整理する（例: /etc/logrotate.d/crypto-analyzer）
#      /path/to/logs/paper.log { weekly  rotate 8  compress  missingok  copytruncate }
target/release/crypto-analyzer book-stats --exchange bitbank --pair btc_jpy --notional 50000

# 9. 市場イベントを登録して、成績を切り分ける・売買ルールの有無を比べる
target/release/crypto-analyzer catalog import catalog/market_events.toml   # examples/market_events.template.toml を記入して
target/release/crypto-analyzer backtest --config run.local.toml            # [event_rule]・[anomaly_rule] なし
target/release/crypto-analyzer backtest --config run.rules.local.toml      # 同じ設定に [event_rule] などを加えたもの
target/release/crypto-analyzer report --run 2                              # 見送りの回数と、イベント期間との切り分けを表示
target/release/crypto-analyzer compare --rule-peers-of 1

# 10. 複数パターン（順張り・逆張り・BTC 保有など）を同じ期間で並べ、損益とリスクで比べる
#     比較は参考です。良し悪しの判断や推奨はせず、動いている候補の設定も自動で切り替えません
target/release/crypto-analyzer backtest --config examples/run.hold_btc.example.toml \
  --config examples/run.momentum.example.toml --config examples/run.mean_reversion.example.toml
#     <親の実行ID> は、直前の backtest が表示した「複数パターンの比較を実行 N に記録しました」の N に置き換える
#     --out は新しいファイルにだけ書き出す（既にあるファイルは上書きしない）
target/release/crypto-analyzer risk --children-of <親の実行ID> --window-days 30 --levels 0.1,0.25 --out risk.csv
# デモでも同時に動かせる（足と板の取得は候補の間で共有する）
target/release/crypto-analyzer paper --config a.local.toml --config b.local.toml

# 11. 積立（期間ごとの予算を相場を見て期間内に買い、売らない）を、単純な積立・一括購入・現金と比べる
#     予算・規則・税率は利用者が決める（設定例の値は推奨値ではない）
target/release/crypto-analyzer backtest --config examples/run.accumulate.example.toml
target/release/crypto-analyzer report --run <実行ID>   # 入金の累計・評価額・損益、時間加重の損益率、税額の見込み

# 12. 積立から予定日に売買へ切り替える（含み損が大きければ延期）。切替の日付・延期の設定の違いは候補として比べる
#     切替の時期・延期の条件は利用者が決める（設定例の値は推奨値ではない）
target/release/crypto-analyzer backtest --config examples/run.phases.example.toml
target/release/crypto-analyzer report --run <実行ID>   # 段階ごとの成績、延期の回数・期間・含み損、含み損の日数
```

データベースの既定の場所は `data/crypto-analyzer.db`（`--db` で変更可）。記録は下の「記録を見る（Datasette）」の手順で見られます。

### 常駐運用・バックアップと復元（#31）

デモを常時動く機械（小型 PC・NAS・VPS など）で動かし続けるための機能と手順です。

- **続ける実行の自動再開**: `paper --state-file <ファイル>` を付けると、始めた実行の ID をそのファイルに書きます。次の起動時にファイルがあれば、その実行を続けます（停電・強制終了で `running` のまま残った実行も、ほかのプロセスで動いていなければ続けます）。期間の終わりまで終えた（`finished`）実行のファイルは消し、次は新しく始めます。設定が元の実行と違うなど再開できない場合は、新しく始めずに止まります。
- **二重起動の防止**: 動いている実行は、データベースの隣の `<DB>.run-<実行ID>.lock` をロックします（OS のロックなので、プロセスが終われば外れます）。同じ実行は 2 つのプロセスで動かせません。
- **ロックを取らないプロセスに注意**: 復元と、デモ・閲覧ツールなどとの行き違いは、データベースのロック（`<DB>.lock`）で防ぎます。ロックを取らないプロセス（#31 より前の版の crypto-analyzer、`sqlite3` コマンドや DB Browser for SQLite など SQLite を直接使うツール、ファイルを写すだけのツール）はこの仕組みに入らないため、プログラムからは防げません。版を混ぜて動かさず、ほかのツールで書き込まないでください。読むだけなら閲覧ツールを使い、写しは `cp` ではなく `db backup` で作ります（`-wal` に残った分まで一貫して写すため）。`sqlite3` コマンドで中を確かめるときは、デモを止めるか、写しに対して `-readonly` を付けて開いてください。
- **データベースの置き場所**: 動かす機械のローカルのディスク（直接つないだ外付けドライブを含む）に置きます。SMB・NFS などのネットワークドライブには置かないでください（SQLite のロックと WAL がネットワーク越しでは正しく動かず、壊れることがあります）。ネットワークドライブはバックアップの置き場所に使えます。

#### 常駐（Docker）

`./config/run.toml` に実行設定を置き、条件ファイルの取り込みと足の取得を済ませてから動かします。

- コンテナは、ホストの自分のユーザー（`APP_UID`・`APP_GID`）で動かし、`./data`・`./logs`・`./backup` に書けるようにします。bind mount ではホスト側の権限がそのまま使われるためです。
- `APP_UID`・`APP_GID` を指定しなければ UID 10001 で動きます。その場合は `sudo chown -R 10001:10001 data logs backup` で、そのユーザーに書かせます。
- `restart: unless-stopped` なので、再起動しても同じ実行を続けます。止めるときは `docker compose stop` を使います（中断の合図で `aborted` にして終えます）。

```bash
mkdir -p data config logs backup
export APP_UID=$(id -u) APP_GID=$(id -g)
GIT_HASH=$(git rev-parse --short=12 HEAD) docker compose build
docker compose run --rm paper --db /app/data/crypto-analyzer.db db init
docker compose up -d
docker compose logs -f paper
```

#### 常駐（systemd）

`deploy/systemd/` の例のパスとユーザーを書き換えて、`/etc/systemd/system/` に置きます。タイマーは毎日バックアップを取り、14 世代を残す例です。

```bash
sudo systemctl enable --now crypto-analyzer-paper.service
sudo systemctl enable --now crypto-analyzer-backup.timer
```

#### バックアップ

- デモが動いていても取れます。
- `--keep` を付けたときだけ、古い写しを消します。
- `--state-file` を付けると、状態ファイルの実行 ID を写しの前後で読み、写しの隣（`<写し>.state`）に残します。前後で同じ ID で、その実行が写しにデモの実行として含まれるときだけ残し、そうでなければ警告を出して残しません。復元のときに、状態ファイルをこれに合わせられます。

```bash
target/release/crypto-analyzer db backup --to backup --keep 14 --state-file data/paper.state
target/release/crypto-analyzer db check-backup backup/crypto-analyzer.db.backup-n<番号>-<時刻>-<プロセスID>.bak
```

Docker で動かしている場合は、`backup` をボリュームとして足します。

```bash
docker compose run --rm -v ./backup:/app/backup paper --db /app/data/crypto-analyzer.db db backup --to /app/backup --keep 14 --state-file /app/data/paper.state
```

#### 復元

- デモなど、データベースを使うプロセスを止めてから行います。
- `--yes` を付けなければ、確認だけで何も変えません。
- `--state-file` を付けると、写しの隣に `<写し>.state` があれば、状態ファイルをその実行 ID に合わせます。

```bash
target/release/crypto-analyzer db restore backup/crypto-analyzer.db.backup-n<番号>-<時刻>-<プロセスID>.bak --yes --state-file data/paper.state
```

#### 注意点

- 写しは持ち主だけが読める権限で作ります。写しにも秘密情報は入りません（データベースに秘密情報を置かない方針）。作っている途中の写しは `.partial` の名前で、確かめてから `.bak` に付け替えます（`--keep` の世代には `.bak` だけを数えます）。
- `--keep` は、置き場所にある `<DB のファイル名>.backup-` で始まる写しのうち、同じデータベース（識別子、#42）のものを、作った順の番号（名前の `n<番号>`）で数えて消します（時計が戻っても順がずれません。番号のない古い写しは番号付きより古いものとして数えます。番号のない写しが番号付きより後の時刻にあるとき、また置き場所を一覧できずに番号の代わりに `u-` を付けて作った写しがあるときは、順を決められないので消さずに警告します。不要な写しは手で消してください）。同じファイル名の別の DB（`a/trades.db` と `b/trades.db` など）の写しは、識別子が違うので消しません。ただし識別子のない古い写し（スキーマ v4 より前の版が作ったもの）は区別できず、この DB の写しとして数えるので、同じファイル名の別の DB の古い写しが同じ置き場所にあると `--keep` で消すことがあります。データベースごとに別の置き場所を使うのが安全です。識別子を読めない写し（開けないなど）があれば、どの DB のものか分からないので消さずに警告します。
- 復元は、写しが壊れていないことと、このプログラムで開けるスキーマのバージョンであることを確かめてから行います。写しは SQLite で読み（隣に `-wal` があればその内容も含めて）、一貫した形に写してから使います。そのため、`.before-restore-<時刻>.bak` を `.bak-wal` と一緒に置いたまま、復元元に指定できます。
- 置き換える前のデータベースは、`-wal`・`-shm`・`-journal` も含めて `<DB>.before-restore-<時刻>.bak`（`.bak-wal`・`.bak-shm`・`.bak-journal`）として残します（ハードリンクで残すので中身を読まず、今のデータベースが壊れていても残せます）。置き換えは名前の付け替え 1 回で行うので、途中で止まってもデータベースの場所が空になることはありません。置き換えた後に開けなければ、残した組で元に戻します（戻しきれなければ、その旨と残した場所を示します）。写しが古いスキーマなら、次に開いたときに移行します（#28）。
- 復元は、置き換える前に `<DB>.restore-pending` という印のファイルを作り、状態ファイルを合わせ終えてから消します。停電などで途中で止まると印が残り、印がある間はこのプログラムのコマンドと閲覧ツールが止まります（置き換えの途中のデータベースや、復元したデータベースと古い状態ファイルの組で、デモが動き出さないように）。
- **復元が途中で止まったとき**: 印の内容（写しと、置き換える前のデータベースを残した場所）を確かめ、次のどちらかを行います。
  - 同じ写しで `db restore <写し> --yes --state-file <状態ファイル>` をもう一度行う（印に書き足し、終えれば消します）。前の復元で `--state-file` を付けていた場合は、同じ `--state-file` を付けたときだけやり直せます。
  - 置き換える前に戻すなら、デモなどを止めたまま、残した組（`<DB>.before-restore-<時刻>.bak` と、あれば `.bak-wal`・`.bak-shm`・`.bak-journal`）を、今の `<DB>`・`-wal`・`-shm`・`-journal` に写して戻します（残した組にない隣のファイルは消します）。やり直しを重ねた場合、印には最初の復元で残した組も書いてあります。戻す先は最初の組です。
  - 印がある間は、そのデータベースでは `report` なども止まります。確かめるときは、戻したデータベースの組（本体と、あれば `-wal`・`-shm`・`-journal`）を別の名前に写し、その写しを `--db` に指定して `report --run <状態ファイルの実行 ID>` を行います。状態ファイルが指す実行があり、内容が合っていることを確かめてから、元の場所の印 `<DB>.restore-pending` を消します。確かめに使った写しは消してください。
  - 戻したときは状態ファイルも確かめます。復元が状態ファイルを書き直した後で止まっていると、状態ファイルの `db=<識別子>` の行は写しのデータベースの識別子になっていて、戻したデータベースではデモが「別のデータベース」として止まります。その場合は、状態ファイルを、戻したデータベースで続ける実行 ID の 1 行だけ（`db=` の行なし）に書き直してください（次にデモが書くときに識別子を付け直します）。
- `--state-file` を付けた復元は、その状態ファイルのロックを取ってから行います。その状態ファイルでデモが動いていれば、復元しません。
- **復元が途中で止まったとき**（停電・強制終了など）: 置き換えの直前に今の `-wal` を消すため、その瞬間に止まると、データベースの場所には `-wal` の分を含まない元のデータベースが残ります。開いてもエラーにはなりませんが、`-wal` にだけあった記録は見えません。次の手順で確かめてから再開してください。
  1. デモなど、データベースを使うプロセスを止めます。
  2. データベースと同じ場所に `<DB>.before-restore-<時刻>.bak`（と `.bak-wal` など）の組が残っているか確かめます。
  3. 残っていれば、`db check-backup` で確かめてから、その `.bak` を復元元に指定して `db restore` をやり直します（`.bak-wal` の内容も含めて戻します）。そのうえで、改めて目的の写しで復元します。
- **復元と状態ファイル**: 状態ファイル（`--state-file`）はデータベースとは別のファイルです。復元した写しより後に始めた実行の ID が残っていると、その実行が写しにないため、次の起動は止まります（新しく始めません）。
  - `db backup --state-file` は、状態ファイルの実行 ID を写しを作る前に読み、その ID のデモの実行が写しにあるときだけ写しの隣（`<写し>.state`）に記録します。写しにない（古い写しを復元した後で状態ファイルを合わせていないときなど）場合は記録せず、警告を出します。記録があれば、`db restore --state-file` で状態ファイルを写しの時点の実行 ID に合わせます（状態ファイルを別にコピーする方法では、コピーの後にデモが新しい実行を始めると、写しにない ID になることがあります）。
  - 記録がない写しを復元したときは、手動で合わせます。`report` などで写しにある実行と状態を確かめてから、続けたい実行の ID を状態ファイルに書くか（`echo <実行ID> > data/paper.state`）、新しく始めるなら状態ファイルを消してから起動してください。
- 定期的なバックアップは OS の機能（systemd のタイマー・cron）で動かします。cron の例（毎日 4:17。パスは置き場所に合わせて書き換え、`crontab -e` で、デモを動かすのと同じユーザーに登録します）:

  ```cron
  17 4 * * * /opt/crypto-analyzer/crypto-analyzer --db /var/lib/crypto-analyzer/crypto-analyzer.db db backup --to /var/backups/crypto-analyzer --keep 14 --state-file /var/lib/crypto-analyzer/paper.state >> /var/log/crypto-analyzer/backup.log 2>&1
  ```

### 記録を見る（Datasette、#16）

記録は [Datasette](https://datasette.io/) で、ブラウザから表や SQL・グラフで見ます。閲覧は取引プロセスとは別のプロセスで、必要なときだけ起動します。

- `127.0.0.1` だけで待ち受けます。ネットワークには公開しません。
- データベースは読み取り専用で開きます。SELECT 以外の SQL は受け付けず、DB ファイルのダウンロードもできません。
- デモの実行中に開いても、デモの書き込みを妨げません（WAL のため）。
- 閲覧ツールはデモなどと同じデータベースのロックを持ちます。動いている間は `db restore` が「使用中」で止まるので、復元するときは閲覧ツールも止めてください。復元の最中は閲覧ツールが起動しません。
- 画面のクエリはスキーマ v2 以上を前提にします。古いデータベースでは起動しないので（終了コード 4）、先に `crypto-analyzer` で一度開いて移行してください（移行前の複製を作ってから移行します）。ただし、移行の起点（#17 の時点の v1）より古いデータベース（v0 や #17 より前の v1）は移行できず、作り直しを求めるエラーになります。その場合はデータベースを作り直してください。
- 閲覧ツールにはログインの仕組みがありません。`127.0.0.1` に届くそのマシンの利用者（と SSH でポート転送できる人）なら、DB ファイルを読む権限がなくても画面から記録を読めます。ほかの人もログインするマシンでは動かさないでください。

```bash
# 1. 入れる（初回だけ。Python 3.11 以上。古い場合は python3.11 などで venv を作る）
python3 -m venv viewer/.venv
viewer/.venv/bin/pip install -r viewer/requirements.txt
```

```bash
# 2. 起動する（Ctrl+C で止める）。http://127.0.0.1:8001/ を開く
viewer/.venv/bin/python viewer/serve.py --db data/crypto-analyzer.db
```

画面（`viewer/queries/*.sql`。データベースの名前のページの「Queries」から開きます）:

| 画面 | 内容 |
|---|---|
| 実行の一覧と要約 | 状態・戦略・最終評価額・損益・損益率・最大ドローダウン・手数料（`v_run_summary`）。入金のある実行の損益率・最大ドローダウンは、入金を除く時間加重の指数で求める（損益率は `report` と同じ）。最大ドローダウンは最初の記録からの下落で、元手からの下落（初回の売買コストなど）は含まないため、`report`（元手が起点）と異なることがある |
| 評価額の推移 | 合計・取引所内・移送済み BTC・入金の累計・含み損益 |
| 比較基準との推移・比較基準との差（最終） | `v_vs_benchmark`・`v_benchmark_final` |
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

**別の PC から見る**（デモを Linux のミニ PC などで動かし、普段使いの Windows の PC のブラウザから見る場合）

閲覧ツールはミニ PC の上で上の手順のとおり起動します（`127.0.0.1` のまま）。Windows からは SSH のポート転送でつなぎます。ポートをネットワークに開けることはしません。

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
- 閲覧ツールを常駐させたい場合は、`deploy/systemd/crypto-analyzer-viewer.service` を使います。この場合も待ち受けは `127.0.0.1` だけです。ユニットの例は、下の「閲覧専用のアカウントで動かす」のアカウントで動かします。復元の最中に起動しようとして止まった場合（終了コード 3）、スキーマが古く止まった場合（終了コード 4）、ロックのファイルを読めない場合（終了コード 6）は自動では再起動しないので、復元・移行・権限を確かめてから `sudo systemctl start crypto-analyzer-viewer` で起動します。データベースの `-wal`・`-shm` がまだない場合（終了コード 7）は、デモなどが一度データベースを開けば読めるようになるので、再起動して待ちます。

**閲覧専用のアカウントで動かす（#43）**

閲覧ツールを取引（デモ）と同じアカウントで動かすと、閲覧ツールに問題があったときにデータベースを書き換えられます。常駐させる場合は、閲覧専用のアカウントに分け、データの置き場を読み取りだけにします。

- 閲覧専用のアカウントは、データの置き場のグループ（例: `crypto-view`）に入れ、ファイルを読むことだけを許します。データの置き場とファイルに書き込めないので、データベース・`-wal`・`-shm`・ロックのファイルを書き換えたり、消したり、名前を変えたりできません。
- WAL モードのデータベースを読むには `-wal`・`-shm` が要ります。閲覧専用のアカウントはこれらを作れないので、crypto-analyzer が作って残します（この版以降は、最後に閉じても消しません）。閲覧ツールは `-shm` を書けなくても読めます（Python の SQLite 3.22 以上。`python3 -c "import sqlite3; print(sqlite3.sqlite_version)"` で確かめます）。
- 閲覧ツールは、データベースのロック（`<DB>.lock`）を読み取りだけで開いて共有で持ちます。グループの人はロックを持てるので、復元やデモの開始を待たせることはできます（データベースは書き換えられません）。

用意する（取引のアカウントを `crypto`、置き場を `/opt/crypto-analyzer/data` とした例。デモ・閲覧ツールを止めてから行います）:

```bash
sudo groupadd --system crypto-view
sudo useradd --system --gid crypto-view --no-create-home --shell /usr/sbin/nologin crypto-viewer
# データの置き場: 持ち主は取引のアカウント、グループは閲覧用。setgid（2）で、新しいファイルも同じグループになる
# （置き場の親 /opt/crypto-analyzer は root のもので、取引のアカウントが書き込めないこと）
sudo chgrp crypto-view /opt/crypto-analyzer/data
sudo chmod 2750 /opt/crypto-analyzer/data
# 取引のアカウントも閲覧のグループに入れる（自分のファイルのグループを crypto-view に変えられるように）
sudo usermod -aG crypto-view crypto
# 今あるデータベースとその -wal・-shm・ロックだけ、グループに読み取りを許す（ほかのファイルは変えない）。
# root ではなく取引のアカウントで行う。置き場は取引のアカウントが書けるので、root で行うと、シンボリック
# リンクに置き換えられたファイルの先（root のファイルなど）の権限まで変えてしまう。取引のアカウントは
# 自分のファイルしか変えられないので、そうしたリンクの先は変わらない（エラーになる）
sudo -u crypto sh -c 'cd /opt/crypto-analyzer/data && for f in crypto-analyzer.db crypto-analyzer.db-wal crypto-analyzer.db-shm crypto-analyzer.db.lock; do [ -e "$f" ] && chgrp crypto-view "$f" && chmod 640 "$f"; done'
# 閲覧ツール（viewer/ と viewer/.venv）は閲覧専用のアカウントが読めるようにする（書き込みは許さない）
sudo chmod -R o+rX /opt/crypto-analyzer/viewer
```

- デモ・バックアップのユニットの例は `UMask=0027` で動き、新しく作るファイルをグループに読み取りだけ許します。手で crypto-analyzer を動かすときも、取引のアカウントで `umask 027` にしてから動かします（`sudo -u crypto sh -c 'umask 027; ...'`）。root など別のアカウントで動かすと、閲覧専用のアカウントが読めないファイルができることがあります。
- 前の版から上げた場合、`<DB>.lock` が持ち主だけ（0600）の権限で残っていれば、上の `chmod` でグループが読めるようにします。`-wal`・`-shm` がなければ、この版でデモを起動する（または `db init` などでデータベースを一度開く）と作られて残ります。
- グループに読み取りを許すのは、データベースとその `-wal`・`-shm`・`<DB>.lock` だけです。実行のロック・状態ファイルのロックは持ち主だけの権限で作ります（グループの人がロックを取って、デモの開始や再開を妨げないように）。
- `db restore` は、今のデータベースのグループの読み取りの権限を、復元したデータベースに引き継ぎます（グループが同じときだけ）。復元の後も、閲覧ツールはそのまま読めます。置き換える前のデータベースを残した組（`<DB>.before-restore-<時刻>.bak` と `.bak-wal`・`.bak-shm`・`.bak-journal`）は、復元を終えると持ち主だけが読める権限にします（閲覧のグループが、もう画面に出ない記録を読み続けないように）。権限を変えられなかったファイルがあれば、復元は終えたうえで、そのファイルと直し方（`chmod 600`）を表示します。残した組で手で元に戻したときは、戻したデータベースと `-wal`・`-shm` を上の `sudo -u crypto sh -c '...'` でグループが読めるようにしてください。やり直しで復元を終えたときは、前の（途中で止まった）復元が残した組も持ち主だけの権限にします。初めての復元（今のデータベースがない）では、置き場が setgid ならそのグループに読ませます。グループが違うなどで持ち主だけの権限になったデータベースは、閲覧ツールが終了コード 7 で止まります。上の `sudo -u crypto sh -c '...'` で直してください（復元をやり直しても権限は変わりません）。

確かめる（デモを動かしたまま）:

```bash
# 1. 閲覧ツールのアカウントから、置き場とデータベース・その隣のファイルに書き込めない（何も表示されなければよい。
#    消せるかを実際に消して試すことはしない）
sudo -u crypto-viewer sh -c 'cd /opt/crypto-analyzer/data && for f in . crypto-analyzer.db*; do [ -w "$f" ] && echo "書き込める: $f"; done'
# 2. 閲覧ツールのアカウントで、読み取りだけで記録を読める（書き込みは readonly で断られる）
sudo -u crypto-viewer /opt/crypto-analyzer/viewer/.venv/bin/python -c '
import sqlite3
c = sqlite3.connect("file:/opt/crypto-analyzer/data/crypto-analyzer.db?mode=ro", uri=True)
print("判断の記録:", c.execute("SELECT COUNT(*) FROM decisions").fetchone()[0])
try:
    c.execute("CREATE TABLE x(a)")
except sqlite3.OperationalError as e:
    print("書き込み:", e)
'
# 3. 閲覧ツールを起動し、デモの判断が増えるにつれて画面の件数も増えることを確かめる
sudo systemctl start crypto-analyzer-viewer
curl -s 'http://127.0.0.1:8001/crypto-analyzer.json?sql=select+count(*)+n+from+decisions&_shape=array'
# 4. デモを止めても、閲覧ツールは読める（-wal・-shm が残る）。デモを起動し直すと、また件数が増える
sudo systemctl stop crypto-analyzer-paper
curl -s 'http://127.0.0.1:8001/crypto-analyzer.json?sql=select+count(*)+n+from+decisions&_shape=array'
sudo systemctl start crypto-analyzer-paper
```

## 状態

- 実装済み（#3）: DB 初期化、条件ファイルの取り込みと時点ごとの参照、bitbank 公開 API からのローソク足取得、CSV 取り込み、バックテスト（未来データの遮断、手数料の履歴、廃止の扱い、移動平均法、利確分の BTC 移送、複数の比較基準）、要約・CSV 出力・総平均法の年別集計
- 実装済み（#4）: モメンタム・ローテーション戦略、パラメータ総当たり（探索用・確認用の期間を分けて実行し、試した組み合わせの数を表示）、結果の一覧と CSV 出力
- 実装済み（#5）: 利回りサービス（ステーキング・貸出）の条件の取り込み、ロック期間・解除待ち・途中解約、報酬・貸借料の付与と年別の所得、利確分の移し先としての貸出、取引所破綻時に保全されない評価額の記録、実行の比較（`compare`）
- 実装済み（#6）: GMOコイン公開 API からのローソク足取得、取引所ごとの条件ファイルのひな形、取引所・手数料体系だけを変えた実行の比較（`compare --peers-of`、CSV 出力）
- 実装済み（#12）: 板を使ったデモ運用（`paper`。公開 API の板で約定を模擬し、約定時の板を記録）、記録した板の集計（`book-stats`）
- 実装済み（#14）: 市場イベントの登録と成績の切り分け（`report`）、予定イベントの前後の売買の見送り・指標からの除外（`[event_rule]`）、異常な値動きの検出による見送り（`[anomaly_rule]`）、ルールの有無だけを変えた実行の比較（`compare --rule-peers-of`）
- 実装済み（#19）: 逆張り（平均回帰）戦略（`mean_reversion`、パラメータ総当たりにも対応）、複数パターンを並べた実行（`backtest`・`paper` に `--config` を複数指定。デモでは足と板の取得を共有）、リスク指標（日次の変動・下方偏差・最大ドローダウン・最悪の日・直近 N 日）と利用者の閾値によるリスク区分（`risk`）。比較は参考で、設定は自動で切り替えない
- 実装済み（#22）: 積立専用モデル（`accumulate`。週または N 日ごとの予算を入金として記録し、急騰後は遅らせる・平均を下回れば前倒し・期限には必ず買う。売らない）、入金を考えた時間加重の損益率（`report`・`compare`・`risk`）、単純な積立・一括購入の比較基準（`dca:first_day`・`lump:<銘柄>`）、利用者が指定した税率での税額の見込み（`[tax]`）
- 実装済み（#23）: 段階の切替（`[[phases]]`。例: 積立から予定日に売買へ。保有は売らずに引き継ぐ）、含み損による切替の延期（日時指定・無期限。無期限は明示したときだけ）、延期と含み損の期間の見える化（`report`・`risk`）、税率の期間（`[[tax.periods]]`）
- 実装済み（#17）: デモの再開（`paper --resume <実行ID>`。判断時刻ごとに保存した状態の写しから、保有・取得単価・利回りサービスの口・比較基準・積立と入金・段階の切替・戦略の状態を戻し、同じ実行 ID のまま続ける。設定が違う・写しが残高の記録と一致しない場合は拒否）、ログのファイル出力（`--log-file`）
- 実装済み（#28）: スキーマの移行（既存のデータベースを `migrations/` の移行 SQL で最新にする。移行の前に複製を作る）
- 実装済み（#31）: 常駐運用（`paper --state-file` での自動再開、実行のロックによる二重起動の防止、Docker・systemd の例）、データベースのバックアップ・写しの確認・復元（`db backup`・`db check-backup`・`db restore`）
- 実装済み（#16）: Datasette での閲覧（`viewer/serve.py`、`127.0.0.1` だけ・読み取り専用。画面のクエリ `viewer/queries/`）、別の PC から SSH のポート転送で見る手順
- 実装済み（#27）: 判断時刻が抜けたとき（デモの中断・足の欠け）の積立は、再開した期間の 1 回分だけ入金・購入し残りは見送る扱いに揃えた。逆張りの保有の上限は既定で時間（足の本数）で数える（`hold_basis = "decisions"` で判断の回数）
- 実装済み（#36）: 入金のある実行で、ビュー（実行の要約・日次損益・市場イベントの切り分け）の損益・損益率に入金額を入れない（スキーマ v2）
- 実装済み（#15）: ストレスシナリオ（`[scenario]`。廃止時の換金割引、取引所内資産の毀損。移送済みの BTC は減らない。比較基準にも同じシナリオを当てる。バックテストのみ）、シナリオだけを変えた実行の比較（`compare --scenario-peers-of`）
- 実装済み（#20）: 評価分析（`evaluate`。ウォークフォワードで探索用の期間ごとに係数を選び直後の確認用の期間の成績を見る、組み合わせごとの成績のばらつき、直近の探索用の期間での係数の推定と根拠・安定性・過剰適合の目安、提案から実行設定を書き出す `--write-config`）、デモの中断した区間を除いた指標と実績の下限（`risk --exclude-gaps --min-days`）。推定は過去のデータからの計算で、推奨ではない
- 実装済み（#32）: 実行の記録の一覧と大きさ（`runs list`）、指定した実行の記録の削除（`runs delete`。既定は確認だけ、親を指定すると子もまとめて消す、デモ・running・本番の実行は守る）、容量を戻す `db vacuum`、消した実行の ID を使い回さない（スキーマ v3、`deleted_runs`）
- 実装済み（#42）: データベースの識別子（スキーマ v4）。状態ファイル・写しの隣の記録に一緒に残し、別のデータベースとの組み合わせを起動・復元で止める。`--keep` は同じデータベースの写しだけを消す（識別子のない v4 より前の写しは区別できず、同じファイル名なら別の DB のものでも消すことがあるので、DB ごとに置き場所を分ける）
- 実装済み（#43）: 閲覧ツールを閲覧専用のアカウントで動かす（データの置き場を読み取りだけにする）。WAL の `-wal`・`-shm` を閉じても残す、データベースのロックをグループが読める権限で作る、閲覧ツールはロックを読み取りだけで開く、復元でグループの読み取りの権限を引き継ぐ。systemd の例を閲覧専用のアカウント・`UMask=0027` に更新。あわせて、復元したデータベースが WAL でないまま残っていた問題を直した（開くたびに WAL にする）

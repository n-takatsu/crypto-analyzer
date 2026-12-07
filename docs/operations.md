# 運用（デモ運用・常駐・バックアップと復元）

デモ運用の動かし方と、デモを常時動く機械（小型 PC・NAS・VPS など）で動かし続けるための手順です。最初のセットアップは [README の「はじめかた（コマンドで行う）」](../README.md#はじめかたコマンドで行う)を参照してください。

- [デモ運用](#デモ運用)
- [常駐運用の仕組みと注意](#常駐運用の仕組みと注意)
- [常駐（Docker）](#常駐docker)
- [常駐（systemd）](#常駐systemd)
- [バックアップ](#バックアップ)
- [復元](#復元)
- [写しと復元の詳細](#写しと復元の詳細)
- [復元が途中で止まったとき](#復元が途中で止まったとき)
- [復元と状態ファイル](#復元と状態ファイル)
- [定期的なバックアップ](#定期的なバックアップ)
- [リリースを作る（管理する人向け）](#リリースを作る管理する人向け)
- [リポジトリの公開と、公開したあとの設定（管理する人向け）](#リポジトリの公開と公開したあとの設定管理する人向け)

## デモ運用

実時間で判断し、公開 API の板で約定を模擬します。API キーは要りません。`Ctrl+C` で中断します。

```bash
target/release/crypto-analyzer paper --config examples/run.hold_btc.example.toml
```

### 起動時の手数料の確かめ

- 起動・再開のたびに、最初の判断の前に、公開 API で現在の手数料を確かめます。登録済みの売買ペアだけが対象です。
- 登録済みの値と違えば、今から始まる行を足して、新しい値でそのまま続けます。前に確かめた時刻から今までは「改定日が分からない期間」として記録され、その期間にかかるバックテストは止まります。改定日を確かめて行を足す手順は [手数料の履歴を補う](usage.md#手数料の履歴を補う) を参照してください。
- 値が同じでも、前に確かめてから 24 時間（`--unchecked-hours` で変更）より長く空いていれば、その期間を「確かめていない期間」として記録して知らせます。その間に改定されて元の値に戻った場合は検出できないためです。
- 取得に失敗しても、警告して登録済みの値で続けます。`--no-fee-check` で確かめを行いません。
- 動き続けているデモは、起動し直すまで確かめません。

### ログをファイルに残す・中断した実行を続ける

- `--log-file` で、ログをファイルにも残します（`logs/` は `.gitignore` 済み）。
- 中断した実行は、同じ設定で `--resume <実行ID>` を付けると、同じ実行 ID のまま続けられます。

```bash
target/release/crypto-analyzer --log-file logs/paper.log paper --config examples/run.hold_btc.example.toml
target/release/crypto-analyzer --log-file logs/paper.log paper --config examples/run.hold_btc.example.toml --resume <実行ID>
```

再開するときの注意:

- 停電などで `running` のまま残った実行は、別のプロセスで動いていないことを確かめてから `--force-running` を付けます。
- 中断中に積立の期間がいくつ始まっていても、再開時の入金・購入は 1 回分だけです（残りは見送ります）。
- プログラムの版や条件ファイル（手数料・銘柄リストなど）が元の実行と違えば、警告して再開の履歴に残します。

### ログファイルを整理する

ログファイルは追記するだけなので、長く動かす場合は logrotate などで整理します。たとえば `/etc/logrotate.d/crypto-analyzer` に次のように書きます。

```text
/path/to/logs/paper.log { weekly  rotate 8  compress  missingok  copytruncate }
```

### 板の集計を見る

デモで記録した板を集計します。

```bash
target/release/crypto-analyzer book-stats --exchange bitbank --pair btc_jpy --notional 50000
```

## 常駐運用の仕組みと注意


- **続ける実行の自動再開**: `paper --state-file <ファイル>` を付けると、始めた実行の ID をそのファイルに書きます。次の起動時にファイルがあれば、その実行を続けます（停電・強制終了で `running` のまま残った実行も、ほかのプロセスで動いていなければ続けます）。期間の終わりまで終えた（`finished`）実行のファイルは消し、次は新しく始めます。設定が元の実行と違うなど再開できない場合は、新しく始めずに止まります。
- **二重起動の防止**: 動いている実行は、データベースの隣の `<DB>.run-<実行ID>.lock` をロックします（OS のロックなので、プロセスが終われば外れます）。同じ実行は 2 つのプロセスで動かせません。
- **ロックを取らないプロセスに注意**: 復元と、デモ・閲覧ツールなどとの行き違いは、データベースのロック（`<DB>.lock`）で防ぎます。ロックを取らないプロセス（#31 より前の版の crypto-analyzer、`sqlite3` コマンドや DB Browser for SQLite など SQLite を直接使うツール、ファイルを写すだけのツール）はこの仕組みに入らないため、プログラムからは防げません。版を混ぜて動かさず、ほかのツールで書き込まないでください。読むだけなら閲覧ツールを使い、写しは `cp` ではなく `db backup` で作ります（`-wal` に残った分まで一貫して写すため）。`sqlite3` コマンドで中を確かめるときは、デモを止めるか、写しに対して `-readonly` を付けて開いてください。
- **データベースの置き場所**: 動かす機械のローカルのディスク（直接つないだ外付けドライブを含む）に置きます。SMB・NFS などのネットワークドライブには置かないでください（SQLite のロックと WAL がネットワーク越しでは正しく動かず、壊れることがあります）。ネットワークドライブはバックアップの置き場所に使えます。

## 常駐（Docker）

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

## 常駐（systemd）

`deploy/systemd/` の例のパスとユーザーを書き換えて、`/etc/systemd/system/` に置きます。タイマーは毎日バックアップを取り、14 世代を残す例です。

```bash
sudo systemctl enable --now crypto-analyzer-paper.service
sudo systemctl enable --now crypto-analyzer-backup.timer
```

## バックアップ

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

## 復元

- デモなど、データベースを使うプロセスを止めてから行います。
- `--yes` を付けなければ、確認だけで何も変えません。
- `--state-file` を付けると、写しの隣に `<写し>.state` があれば、状態ファイルをその実行 ID に合わせます。

```bash
target/release/crypto-analyzer db restore backup/crypto-analyzer.db.backup-n<番号>-<時刻>-<プロセスID>.bak --yes --state-file data/paper.state
```
## 写しと復元の詳細

### 写し

- 写しは持ち主だけが読める権限で作ります。写しにも秘密情報は入りません（データベースに秘密情報を置かない方針）。作っている途中の写しは `.partial` の名前で、確かめてから `.bak` に付け替えます（`--keep` の世代には `.bak` だけを数えます）。
- `--keep` は、置き場所にある `<DB のファイル名>.backup-` で始まる写しのうち、同じデータベース（識別子、#42）のものを、作った順の番号（名前の `n<番号>`）で数えて消します（時計が戻っても順がずれません。番号のない古い写しは番号付きより古いものとして数えます。番号のない写しが番号付きより後の時刻にあるとき、また置き場所を一覧できずに番号の代わりに `u-` を付けて作った写しがあるときは、順を決められないので消さずに警告します。不要な写しは手で消してください）。同じファイル名の別の DB（`a/trades.db` と `b/trades.db` など）の写しは、識別子が違うので消しません。ただし識別子のない古い写し（スキーマ v4 より前の版が作ったもの）は区別できず、この DB の写しとして数えるので、同じファイル名の別の DB の古い写しが同じ置き場所にあると `--keep` で消すことがあります。データベースごとに別の置き場所を使うのが安全です。識別子を読めない写し（開けないなど）があれば、どの DB のものか分からないので消さずに警告します。

### 復元の流れ

- 復元は、写しが壊れていないことと、このプログラムで開けるスキーマのバージョンであることを確かめてから行います。写しは SQLite で読み（隣に `-wal` があればその内容も含めて）、一貫した形に写してから使います。そのため、`.before-restore-<時刻>.bak` を `.bak-wal` と一緒に置いたまま、復元元に指定できます。
- 置き換える前のデータベースは、`-wal`・`-shm`・`-journal` も含めて `<DB>.before-restore-<時刻>.bak`（`.bak-wal`・`.bak-shm`・`.bak-journal`）として残します（ハードリンクで残すので中身を読まず、今のデータベースが壊れていても残せます）。置き換えは名前の付け替え 1 回で行うので、途中で止まってもデータベースの場所が空になることはありません。置き換えた後に開けなければ、残した組で元に戻します（戻しきれなければ、その旨と残した場所を示します）。写しが古いスキーマなら、次に開いたときに移行します（#28）。
- 復元は、置き換える前に `<DB>.restore-pending` という印のファイルを作り、状態ファイルを合わせ終えてから消します。停電などで途中で止まると印が残り、印がある間はこのプログラムのコマンドと閲覧ツールが止まります（置き換えの途中のデータベースや、復元したデータベースと古い状態ファイルの組で、デモが動き出さないように）。
- `--state-file` を付けた復元は、その状態ファイルのロックを取ってから行います。その状態ファイルでデモが動いていれば、復元しません。

## 復元が途中で止まったとき

停電・強制終了などで復元が途中で止まったときの手順です。止まった時点によって、確かめることが違います。

### 印（`<DB>.restore-pending`）が残っているとき

印の内容（写しと、置き換える前のデータベースを残した場所）を確かめ、次のどちらかを行います。

- 同じ写しで `db restore <写し> --yes --state-file <状態ファイル>` をもう一度行う（印に書き足し、終えれば消します）。前の復元で `--state-file` を付けていた場合は、同じ `--state-file` を付けたときだけやり直せます。
- 置き換える前に戻すなら、デモなどを止めたまま、残した組（`<DB>.before-restore-<時刻>.bak` と、あれば `.bak-wal`・`.bak-shm`・`.bak-journal`）を、今の `<DB>`・`-wal`・`-shm`・`-journal` に写して戻します（残した組にない隣のファイルは消します）。やり直しを重ねた場合、印には最初の復元で残した組も書いてあります。戻す先は最初の組です。
- 印がある間は、そのデータベースでは `report` なども止まります。確かめるときは、戻したデータベースの組（本体と、あれば `-wal`・`-shm`・`-journal`）を別の名前に写し、その写しを `--db` に指定して `report --run <状態ファイルの実行 ID>` を行います。状態ファイルが指す実行があり、内容が合っていることを確かめてから、元の場所の印 `<DB>.restore-pending` を消します。確かめに使った写しは消してください。
- 戻したときは状態ファイルも確かめます。復元が状態ファイルを書き直した後で止まっていると、状態ファイルの `db=<識別子>` の行は写しのデータベースの識別子になっていて、戻したデータベースではデモが「別のデータベース」として止まります。その場合は、状態ファイルを、戻したデータベースで続ける実行 ID の 1 行だけ（`db=` の行なし）に書き直してください（次にデモが書くときに識別子を付け直します）。

### 置き換えの直前で止まったとき

置き換えの直前に今の `-wal` を消すため、その瞬間に止まると、データベースの場所には `-wal` の分を含まない元のデータベースが残ります。開いてもエラーにはなりませんが、`-wal` にだけあった記録は見えません。次の手順で確かめてから再開してください。

1. デモなど、データベースを使うプロセスを止めます。
2. データベースと同じ場所に `<DB>.before-restore-<時刻>.bak`（と `.bak-wal` など）の組が残っているか確かめます。
3. 残っていれば、`db check-backup` で確かめてから、その `.bak` を復元元に指定して `db restore` をやり直します（`.bak-wal` の内容も含めて戻します）。そのうえで、改めて目的の写しで復元します。

## 復元と状態ファイル

状態ファイル（`--state-file`）はデータベースとは別のファイルです。復元した写しより後に始めた実行の ID が残っていると、その実行が写しにないため、次の起動は止まります（新しく始めません）。

- `db backup --state-file` は、状態ファイルの実行 ID を写しを作る前に読み、その ID のデモの実行が写しにあるときだけ写しの隣（`<写し>.state`）に記録します。写しにない（古い写しを復元した後で状態ファイルを合わせていないときなど）場合は記録せず、警告を出します。記録があれば、`db restore --state-file` で状態ファイルを写しの時点の実行 ID に合わせます（状態ファイルを別にコピーする方法では、コピーの後にデモが新しい実行を始めると、写しにない ID になることがあります）。
- 記録がない写しを復元したときは、手動で合わせます。`report` などで写しにある実行と状態を確かめてから、続けたい実行の ID を状態ファイルに書くか（`echo <実行ID> > data/paper.state`）、新しく始めるなら状態ファイルを消してから起動してください。

## 定期的なバックアップ

定期的なバックアップは OS の機能（systemd のタイマー・cron）で動かします。cron の例（毎日 4:17。パスは置き場所に合わせて書き換え、`crontab -e` で、デモを動かすのと同じユーザーに登録します）:

```cron
17 4 * * * /opt/crypto-analyzer/crypto-analyzer --db /var/lib/crypto-analyzer/crypto-analyzer.db db backup --to /var/backups/crypto-analyzer --keep 14 --state-file /var/lib/crypto-analyzer/paper.state >> /var/log/crypto-analyzer/backup.log 2>&1
```

## リリースを作る（管理する人向け）

ビルド済みの実行ファイルは、タグを push すると GitHub Actions（`.github/workflows/release.yml`）がビルドしてリリースに置きます（#53）。

1. `main` に取り込む内容を決め、`Cargo.toml` の `version` を上げる（`develop` で PR にして、`main` へ取り込む）。
2. `main` の取り込んだコミットに、`v` を付けた同じ版のタグを付けて push する。

   ```bash
   git switch main
   git pull --ff-only
   git tag v0.1.0
   git push origin v0.1.0
   ```

3. Actions の `release` が、Windows（`x86_64-pc-windows-msvc`、.zip）と Linux（`x86_64-unknown-linux-musl`、静的リンク、.tar.gz）向けにビルドし、`--help` と `db init` で起動を確かめてから、タグと同じ名前のリリースを作って置く（`SHA256SUMS.txt` も置く）。Windows はインストーラ `crypto-analyzer-setup-v<版>.exe`（Inno Setup、`installer/crypto-analyzer.iss`、#96）も作って置く。

- タグと `Cargo.toml` の版が違うと、ビルドの前に止まる。
- 中身は実行ファイル・`README.md`・`examples/`・ライセンス（`LICENSE-MIT`・`LICENSE-APACHE`・`THIRD_PARTY_LICENSES.txt`）。インストーラにも、ライセンスの三つを入れる。閲覧ツール（Datasette）は Python で入れるので含めない（docs/viewer.md）。
- 実行の記録（`runs.code_version`）には、タグのコミットを残す。
- 実行ファイルには署名をしていない。Windows では、初めて起動するときに SmartScreen の確認が出ることがある。
- リリースは誰でも取得できる（公開のリポジトリ、#103）。
- `THIRD_PARTY_LICENSES.txt`（外部の部品のライセンスの一覧）は、ビルドのたびに cargo-about で作る（`about.toml`・`about.hbs`、#98）。`about.toml` の許すライセンスにない部品が入ると、ここで止まる。そのときは、その部品のライセンスで実行ファイルを配ってよいかを確かめ、よければ `about.toml` に足す（ソースの公開を求める GPL などは足さず、部品を替える）。
- `.github/workflows/release.yml`・`installer/`・`about.toml`・`about.hbs`・`Cargo.lock` を変える PR では、リリースは作らずに、ビルドと起動の確認（とインストーラの作成）だけを行う。
- インストーラの `AppId` は変えない（変えると、別のアプリとして入り、前の版のアンインストールの登録が残る）。

## リポジトリの公開と、公開したあとの設定（管理する人向け）

一般の人に試してもらい、コードも見てもらうため、リポジトリを公開する（#103）。

公開の前に確かめること:

- 履歴（すべてのブランチ・タグ）に、API キー・トークン・秘密鍵・ウォレットアドレス・データベースや設定ファイルがないこと。
- コミットの作成者のメールアドレスは公開される。GitHub の「Settings → Emails」で「Keep my email addresses private」を有効にすると、それ以降に GitHub の画面で作るコミットは noreply のアドレスになる（すでにあるコミットは変わらない）。
- Issue・PR の本文やコメントに、手元のフォルダーの場所・操作画面の URL（合言葉）・個人の情報を書いていないこと。

公開は「Settings → General → Danger Zone → Change repository visibility」で行う（取り消しはできるが、公開していた間に取得された内容は戻らない）。

公開したあとに設定すること:

1. ブランチを守る（「Settings → Rules → Rulesets」）。`main` と `develop` に対して:
   - 直接の push と強制 push・削除を禁止し、PR を必須にする。
   - CI（`.github/workflows/ci.yml`）の `fmt・clippy`・`test (ubuntu-latest)`・`test (windows-latest)` の成功を必須にする。
2. 弱点の非公開の報告を受けられるようにする（「Settings → Code security → Private vulnerability reporting」を有効にする。SECURITY.md の案内先）。
3. 初めての人の PR で Actions を動かす前に承認を求める（「Settings → Actions → General → Fork pull request workflows」。既定のままでよい）。
4. 必要なら Discussions を有効にする（質問や雑談を Issue と分けたいとき）。

- 公開のリポジトリでは、Actions（CI・リリース）は無料で使える。
- 意見は Issue のひな形（不具合・分かりにくかった所・要望）で受ける。ラベルは `bug`・`ux`・`enhancement`。

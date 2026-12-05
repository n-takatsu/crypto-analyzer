# 使い方（検証を深める）

[README の「はじめかた」](../README.md#はじめかた)で、最初のバックテストを動かした後の手順です。どの節も、条件の登録とローソク足の取得を済ませてある前提です。

- [操作画面を開く](#操作画面を開く)
- [初回の手順を個別のコマンドで行う](#初回の手順を個別のコマンドで行う)
- [手数料の履歴を補う](#手数料の履歴を補う)
- [パラメータの総当たり](#パラメータの総当たり)
- [評価分析（ウォークフォワード）](#評価分析ウォークフォワード)
- [実行を並べて比較する](#実行を並べて比較する)
- [取引所だけを変えて比べる](#取引所だけを変えて比べる)
- [市場イベントで成績を切り分ける](#市場イベントで成績を切り分ける)
- [複数パターンを並べて比べる](#複数パターンを並べて比べる)
- [積立を比べる](#積立を比べる)
- [積立から売買へ切り替える](#積立から売買へ切り替える)
- [不要な実行の記録を消す](#不要な実行の記録を消す)

デモ運用は [運用](operations.md) を参照してください。

## 操作画面を開く

`ui` で、ブラウザから使う操作画面を開きます（#51）。今の版でできることは次のとおりです。

- ホーム: データベースの版、最近の実行結果（新しい 5 件。番号から結果のページへ）、デモの状態（動いているか、最後の判断）、閲覧ツールへのリンク。
- 初回セットアップ: `setup` と同じ処理（取引所・銘柄・比較基準・開始日・元手を選び、条件の登録・銘柄リストの作成・日足の取得・実行設定ファイルの作成まで）。実行設定ファイルは、操作画面を起動したフォルダーに作ります（フォルダーを含まない `*.toml` の名前だけ。同じ名前のファイルがあれば作りません）。
  「まとめて試す」（既定で選んであります）を選ぶと、バイ・アンド・ホールドに加えて、モメンタム・ローテーションと平均回帰（逆張り）の実行設定（ファイル名の後ろに `.momentum`・`.mean_reversion` を付けた名前）も作り、3 つを複数パターンの比較として続けて実行します。ほかの 2 つの戦略のパラメータは `examples/run.*.example.toml` と同じ動作確認用の例で、推奨値ではありません。
- 試算（#79）: 日足のある銘柄から、期間・銘柄・戦略・パラメータを選んで「グラフを更新」すると、右側の決まった場所に結果（推移のグラフと比較の表）が出ます。試算はデータベースに記録しません（条件と日足をメモリー上に写して計算します）。残したいものだけ「実行として保存」を押すと、ふつうのバックテストとして記録します（選んだ銘柄と同じ銘柄の銘柄リストがあればそれを使い、なければ `試算-BTC-ETH` のような名前で作ります）。初めの値は動作確認用の例で、推奨値ではありません。同じ期間でパラメータを何度も変えて良い結果を探すと、その期間にだけ合った値になりやすい（過剰な当てはめ）ので、別の期間でも確かめてください。
- 取引所・銘柄: 公開 API からの登録（`catalog sync` と同じ）、売買ペアの一覧、銘柄リストの作成・銘柄の追加・今からの除外。
- 手数料: 手数料の行の追加・修正（条件ファイルの `[[fee_schedules]]` を取り込むのと同じ）、履歴の一覧、足りない期間・確かめられていない期間（`catalog gaps` と同じ）。
- ローソク足: 公開 API からの取得（`fetch` と同じ）、保存済みの足の一覧。
- 実行結果: バックテストの実行の一覧（新しい順、50 件ずつ。最終評価額と、同じ条件の実行つき）。番号を押すと、比較とリスクの表・推移のグラフのページを開きます。
  同じ条件（取引所・銘柄リスト・戦略とパラメータ・手数料・約定の見積もり・期間・元手・足の間隔など）で前に動かした実行があると、一覧の「同じ条件の実行」の列と結果のページで知らせます（複数パターンの比較の行は、「候補 → 同じ条件の実行」を候補ごとに 1 行ずつ示します）。同じ条件なら結果も同じになるので、要らない実行は `runs delete --run 番号` で消せます（あとでローソク足を取り直した・プログラムを更新した場合は、結果が変わることがあります）。上の帯の「実行結果」から、どのページからでも開けます。
- 条件ファイルに書き出す: 登録済みの条件を、`catalog import` で取り込める TOML としてダウンロードします（`catalog export` と同じ）。
- バックテスト（#57）: 実行設定ファイルの作成、実行、比較とリスクの表（`compare`・`risk` と同じ表）・比較基準との推移のグラフ、最近の実行の一覧。
  - 実行設定ファイルは、操作画面を起動したフォルダーに作ります（同じ名前のファイルがあれば作りません）。期間は 1 年前から今日まで、元手は初回セットアップと同じ額で始めます。空の欄（選んだ戦略に要る欄を含む）があれば、まとめて示し、入れた値を残したままフォームを出し直します。画面で選べる戦略は、バイ・アンド・ホールド（hold）・モメンタム・ローテーション（momentum_rotation）・平均回帰（逆張り、mean_reversion）だけです。積立・段階の切替・予定イベントのルールなどは、ファイルを直接書いてください。パラメータに既定の値はありません（本ツールは値を推奨しません）。
  - 実行は、そのフォルダーの実行設定ファイルから選びます（`[run]` のない TOML、たとえば `Cargo.toml` や条件ファイルは並べません。TOML として読めないファイルは「使えない実行設定ファイル」に理由とともに出します）。2 つ以上選ぶと、`backtest --config A --config B` と同じ複数パターンの比較になります。
  - 始めるとすぐに実行 ID を返し、実行のページが状態（`runs.status`）を 2 秒ごとに読み直します。同時に動かせるのは 1 つだけです。動かしている間は、条件の登録・手数料・ローソク足の取得・初回セットアップの送信を断ります（終わってから送ってください）。同じ要求を自動では送り直さないので、始めたかどうかは「最近の実行」で確かめてください。
  - バックテストは操作画面のプロセスの中で動きます。操作画面を止めると、動いているバックテストは `running` のまま残ります（「中断」と表示し、比較には含めません。片付けは下の `runs delete --include-running` で行います）。
  - 総当たり（`grid`）・評価分析（`evaluate`）の結果は、実行のページで見られます。実行はコマンドで行います。

画面では、戦略・パラメータ・比較基準を日本語の名前で示し、各ページの「用語の説明」で意味を説明します（#79）。実行設定ファイルのキーは英語のままです。画面の名前とキーの対応は次のとおりです。

| 画面の名前 | 実行設定ファイルのキー |
|---|---|
| バイ・アンド・ホールド | `hold`（比較基準は `hold:<銘柄>`） |
| モメンタム・ローテーション | `momentum_rotation` |
| 平均回帰（逆張り） | `mean_reversion` |
| 銘柄リスト X を均等にバイ・アンド・ホールド | 比較基準 `equal_weight:X` |
| 現金のまま | 比較基準 `cash` |
| 判定期間（足の本数） | `lookback` |
| 乗り換えの閾値 | `switch_threshold`（0.04 = 4 ポイント差） |
| 待機の基準（騰落率） | `min_return` |
| 売買コストを閾値に上乗せする | `cost_aware` |
| 買いの基準（下落率） | `entry_drop` |
| 最長の保有期間（足の本数） | `max_hold_bars` |
| スプレッド（片側）・スリッページ・上場廃止時のスリッページ | `half_spread_rate`・`slippage_rate`・`delist_slippage_rate` |

銘柄と比較基準は、データベースに登録済みの売買ペア（円建て）と銘柄リストから選べます。初回セットアップ・銘柄リストの銘柄と、実行設定の比較基準はチェックボックス（いくつでも選べます）、実行設定の保有する銘柄（hold）はプルダウンです。選択肢にない銘柄・比較基準は、隣の欄にカンマ区切りで打てます（チェックした値と合わせて使い、重なりは 1 つにします）。選択肢は登録済みの売買ペアから作るので、ほかの銘柄も選びたいときは、先に「取引所・銘柄」で公開 API から登録してください。

送った内容に漏れや誤りがあって断ったときは、元のページを出し直し、送ったフォームに入れた値を残したまま、その直前に理由を示します（入れ直さずに直せます）。

公開 API への問い合わせ（登録・足の取得・初回セットアップ）は、終わるまで画面が応答しません。

### 画面と条件ファイルの両方で直すとき

画面で登録した条件は、データベースに直接書きます。条件ファイルを `catalog import` で取り込むと、取引所・ペア・適用開始などが同じ行は、取り込んだ値で上書きされます。

- 画面で直した後に、古い条件ファイルを取り込み直すと、古い値に戻ります。条件ファイルで管理するなら、画面で直した後に「条件ファイルに書き出す」（または `catalog export --out <ファイル>`）で書き出し、そのファイルを元に管理してください。
- 書き出したファイルには、公開 API で確かめた記録と、確かめられていない期間は含みません（データベースにだけ残ります）。

```bash
target/release/crypto-analyzer ui
```

- 待ち受けるのは `127.0.0.1` だけです（既定のポートは 8765。`--port` で変えられます）。起動すると、合言葉を含む URL（`http://localhost:8765/<合言葉>/`）を表示します。この URL をブラウザで開きます。
- 合言葉は起動ごとに変わります。同じ URL は、持ち主だけが読めるファイル `<データベース>.ui-<ポート>.url`（Unix では 0600）にも書き、`Ctrl+C` で止めると消します。URL を人に渡さないでください（合言葉が分かれば、画面から書き込めます）。
  - Windows では権限を 0600 にできないので、ファイルはデータベースのフォルダーの権限を引き継ぎます。ほかの人が読めるフォルダーに置かないでください。
- 合言葉のない URL、違う `Host`（`127.0.0.1`・`localhost` と待ち受けるポート以外）、ほかのサイトからの書き込みには、中身を返しません。
- データベースは移行しません。版が合わないときは、起動せずに止まって案内を出します。
  - 古い版: デモ・閲覧ツールなど、データベースを使うほかのプロセスを止めてから `crypto-analyzer db init` で移行し、起動し直します。
  - 新しすぎる版（プログラムが古い）: 版に合う新しいプログラムを使います。古いプログラムに戻すなら、移行の前の複製（`.v<旧版>-<時刻>.bak`）を使います。
  - 移行できない古い版: データベースを作り直します。
- データベースがなければ、新しく作ってから起動します。
- 起動している間は、ほかのコマンドと同じくデータベースのロックを共有で持ちます（`db restore` はその間は行えません）。
- デモの状態の「止まっている」は、`running` のままで、どのプロセスも動かしていない（実行のロックを取れる）実行です。続けるときはコマンドで再開します（docs/operations.md）。
- 閲覧ツールへのリンクは、画面と同じ名前の `--viewer-port`（既定 8001）を指します。閲覧ツールは別に起動します（[記録を見る](viewer.md)）。

### 別の PC から開く

閲覧ツールと同じく、SSH のポート転送でつなぎます。転送元と転送先は同じポートにします（`Host` の確認は、待ち受けるポートだけを許すため）。

```bash
ssh -N -L 8765:127.0.0.1:8765 <ユーザー>@<マシン>
```

ブラウザでは、マシンで表示された URL（`http://localhost:8765/<合言葉>/`）を開きます。違うポートに転送すると断られます。

## 初回の手順を個別のコマンドで行う

README の `setup` が行うことを、1 つずつコマンドで行う手順です。日足以外の間隔を使うとき、条件ファイルから登録するときなどに使います。

### データベースを作る

既定の場所は `data/crypto-analyzer.db` です（`--db` で変えられます）。

```bash
target/release/crypto-analyzer db init
```

### 取引所の条件を登録する

- ローソク足を取得するより先に、取引所と売買ペアを登録します。
- `catalog sync` で、取引所の公開 API から売買ペア・最小注文数量・現在の手数料を取得して登録します。API キーは要りません。
- 公開 API で分かるのは現在の手数料だけです。過去の期間を検証するには、`--since` で「この日から手数料は変わっていない」とみなす日を指定します。指定した日から今までは「確かめていない期間」として記録され、バックテストの前に知らせます。改定の履歴を正確に入れるときは、条件ファイルで足します（[使い方](#手数料の履歴を補う)）。
- `--watchlist` と `--asset` で、検証する銘柄のリストを作ります。どの銘柄を入れるかは利用者が決めます。

```bash
target/release/crypto-analyzer catalog sync --exchange bitbank --pair btc_jpy --pair eth_jpy \
  --since 2023-01-01 --watchlist main --asset BTC --asset ETH
```

### ローソク足を取得する

- 検証したい期間を決めて取得します。公開 API を使うので、API キーは要りません。
- 銘柄リスト `main` の ETH も判断の対象にするなら、`eth_jpy` も取得します。足のない銘柄は判断から外れます。設定例の比較基準 `hold:ETH`・`equal_weight:main` も ETH の足を使います。

```bash
target/release/crypto-analyzer fetch --pair btc_jpy --interval 1day --from 2023-01-01 --to 2025-01-01
target/release/crypto-analyzer fetch --pair eth_jpy --interval 1day --from 2023-01-01 --to 2025-01-01
```

CSV から取り込むこともできます。

```bash
target/release/crypto-analyzer import-csv --exchange bitbank --pair btc_jpy --interval 1day btc_jpy.csv
```

### 実行設定を用意して、バックテストを実行する

- 設定例をコピーし（`*.local.toml` は `.gitignore` 済み）、`[run]` の `from`・`to` を、ローソク足を取得した期間の中にします。
- 実行の前に、手数料の行がない期間と、確かめていない期間があれば警告します。行がない期間の手数料を使うと、「…時点で有効な手数料（fee_schedules）」が見つからないというエラーで止まります。その場合は [手数料の履歴を補う](#手数料の履歴を補う) の手順で行を足します。

```bash
cp examples/run.hold_btc.example.toml run.local.toml
target/release/crypto-analyzer backtest --config run.local.toml
```

## 手数料の履歴を補う

`catalog sync` が公開 API から取れるのは、現在の手数料だけです。過去の改定は、条件ファイルで補います。

### 足りない期間を確かめる

- `catalog gaps` は、登録済みの売買ペアごとに、手数料の行がない期間と、確かめられていない期間を一覧にします。
- 期間を指定しなければ、そのペアの最も古いローソク足から現在までを調べます。
- `backtest` も、実行の前に、実行の期間について同じものを警告します。

```bash
target/release/crypto-analyzer catalog gaps --exchange bitbank
target/release/crypto-analyzer catalog gaps --exchange bitbank --pair btc_jpy --from 2023-01-01 --to 2025-01-01
```

一覧に出る期間は 3 種類です。

- **手数料の行がない期間**: この期間の手数料を使うと、バックテストが止まります。
- **改定日が分からない期間**: 公開 API の値が登録済みの値と違っていた期間です。この期間のどこかで改定されていますが、改定日は API では分かりません。この期間にかかるバックテストは止まります。
- **手数料を確かめていない期間**: `--since` で「変わっていない」とみなした期間や、前に確かめてから長く空いた期間です。知らせるだけで、バックテストは止めません。この間に改定されていても検出できないので、必要なら公式のお知らせで確かめます。

### 条件ファイルで行を足す

- 改定日と料率を、取引所の公式のお知らせで確かめます。
- ひな形（`examples/catalog.bitbank.template.toml`）の `[[fee_schedules]]` の書き方で、改定日からの行を書きます。行は新しい順に書き足してよく、`effective_to` は通常要りません。取り込み直しても重複しません。
- `catalog sync` が登録した行はペアごとの行です。ペア名（`pair`）のない行は、その時点を覆うペアごとの行がないときにしか使われないので、`catalog sync` の行を直したり、改定日を補ったりするには、必ず `pair = "btc_jpy"` のようにペアを書きます。
  - `catalog sync` が登録した料率そのものを直すときは、既存の行と同じ `effective_from` で書くと、その行を置き換えます。
  - 改定日が分からない期間（`catalog gaps` に出る「改定」の期間）は、その期間の中の改定日から始まる、ペアを書いた行を足すと、補ったとみなして止めなくなります。
  - 改定日が期間の始まりと同じだった（期間の始まりから、もう改定後の料率だった）ときは、期間の始まりから始まる行の料率を、改定後の料率に直します（既存の行と同じ `effective_from` で書けば置き換わります）。これでも補ったとみなします。

```bash
cp examples/catalog.bitbank.template.toml catalog/bitbank.toml
target/release/crypto-analyzer catalog import catalog/bitbank.toml
target/release/crypto-analyzer catalog gaps --exchange bitbank
```

## パラメータの総当たり

モメンタム・ローテーションのパラメータを総当たりで試します。設定例は `examples/grid.momentum.example.toml` です。

```bash
target/release/crypto-analyzer grid --config grid.local.toml --out grid.csv
```

## 評価分析（ウォークフォワード）

期間をずらしながら係数を選び、確認用の期間の成績を見ます。設定例は `examples/walk_forward.momentum.example.toml` です。

- `--write-config` を付けると、直近の期間で選んだ係数で、新しい実行設定ファイルを書き出します。
- 書き出す係数は推定であり、推奨ではありません。動いているデモには反映しません。

```bash
target/release/crypto-analyzer evaluate --config wf.local.toml --out wf.csv --write-config run.proposed.local.toml
```

## 実行を並べて比較する

たとえば、利確分の移し先を外部ウォレットと貸出で変えた 2 回の実行を並べます。

```bash
target/release/crypto-analyzer compare --run 1 --run 2 --haircut 0 --unprotected-haircut 1
```

最悪の場合を仮定した実行（`[scenario]`。設定例の末尾）と、シナリオのない実行を並べることもできます。損失率は仮定の値です。

```bash
target/release/crypto-analyzer compare --scenario-peers-of 1
```

## 取引所だけを変えて比べる

GMOコインの条件ファイルとローソク足を用意してから、取引所だけを変えた実行を並べます。条件ファイルは、「要確認」の箇所を記入してから取り込みます。売買ペアと現在の手数料だけなら、条件ファイルの代わりに `catalog sync --exchange gmocoin` でも登録できます（過去の手数料は [手数料の履歴を補う](#手数料の履歴を補う) を参照）。

```bash
cp examples/catalog.gmocoin.template.toml catalog/gmocoin.toml
target/release/crypto-analyzer catalog import catalog/gmocoin.toml
target/release/crypto-analyzer fetch --exchange gmocoin --pair btc_jpy --interval 1day --from 2024-01-01 --to 2025-01-01
target/release/crypto-analyzer backtest --config examples/run.momentum.gmocoin.example.toml
target/release/crypto-analyzer compare --peers-of 1 --out compare.csv
```

## 市場イベントで成績を切り分ける

市場イベントを登録して、成績を切り分けたり、売買ルールの有無を比べたりします。

- 条件ファイルは `examples/market_events.template.toml` を記入して作ります。
- `run.local.toml` は `[event_rule]`・`[anomaly_rule]` なしの設定、`run.rules.local.toml` は同じ設定に `[event_rule]` などを加えたものです。
- `report` は、見送りの回数と、イベント期間との切り分けを表示します。

```bash
target/release/crypto-analyzer catalog import catalog/market_events.toml
target/release/crypto-analyzer backtest --config run.local.toml
target/release/crypto-analyzer backtest --config run.rules.local.toml
target/release/crypto-analyzer report --run 2
target/release/crypto-analyzer compare --rule-peers-of 1
```

## 複数パターンを並べて比べる

順張り・逆張り・BTC 保有など、複数のパターンを同じ期間で並べ、損益とリスクで比べます。

- 比較は参考です。良し悪しの判断や推奨はせず、動いている候補の設定も自動では切り替えません。
- `<親の実行ID>` は、直前の `backtest` が表示した「複数パターンの比較を実行 N に記録しました」の N に置き換えます。
- `--out` は新しいファイルにだけ書き出します（既にあるファイルは上書きしません）。

```bash
target/release/crypto-analyzer backtest --config examples/run.hold_btc.example.toml \
  --config examples/run.momentum.example.toml --config examples/run.mean_reversion.example.toml
target/release/crypto-analyzer risk --children-of <親の実行ID> --window-days 30 --levels 0.1,0.25 --out risk.csv
```

デモでも、複数のパターンを同時に動かせます。足と板の取得は候補の間で共有します。

```bash
target/release/crypto-analyzer paper --config a.local.toml --config b.local.toml
```

## 積立を比べる

積立（期間ごとの予算を、相場を見て期間内に買い、売らない）を、単純な積立・一括購入・現金と比べます。

- 予算・規則・税率は利用者が決めます。設定例の値は推奨値ではありません。
- `report` は、入金の累計・評価額・損益、時間加重の損益率、税額の見込みを表示します。

```bash
target/release/crypto-analyzer backtest --config examples/run.accumulate.example.toml
target/release/crypto-analyzer report --run <実行ID>
```

## 積立から売買へ切り替える

積立から予定日に売買へ切り替えます（含み損が大きければ延期します）。切替の日付・延期の設定の違いは、候補として比べます。

- 切替の時期・延期の条件は利用者が決めます。設定例の値は推奨値ではありません。
- `report` は、段階ごとの成績、延期の回数・期間・含み損、含み損の日数を表示します。

```bash
target/release/crypto-analyzer backtest --config examples/run.phases.example.toml
target/release/crypto-analyzer report --run <実行ID>
```

## 不要な実行の記録を消す

不要になった実行の記録を消して、容量を管理します。ローソク足などの共有のデータは消しません。

### 一覧を見る

親を持たない実行を、総当たり・評価分析の子の分を合算して並べます。子の実行は `--parent <ID>` か `--all` で見ます。

```bash
target/release/crypto-analyzer runs list
```

### 消す対象を確かめる

- `--yes` を付けるまで、何も消しません。
- 親の実行を指定すると、子の実行もまとめて消します。

```bash
target/release/crypto-analyzer runs delete --run 12 --run 30
target/release/crypto-analyzer runs delete --mode backtest --status failed --started-before 2026-11-01
```

### 消して、容量を戻す

- `--vacuum` で容量を戻します（VACUUM）。データベースを使うほかのプロセスがいれば、消すだけにします。
- デモの実行は `--include-paper`、`running` の実行は `--include-running` を付けたときだけ消します。別のプロセスで動いているデモと、本番の実行は消しません。消したデモの実行 ID を書いた状態ファイルは消しておきます。
- `--include-running` は、止まったまま `running` で残った実行の片付け用です。バックテストも実行している間は実行のロックを持つので（#57）、別のプロセスで動いているバックテストは、`--include-running` を付けても消しません（#57 より前の版で動いているバックテストはロックを持たないので守れません。版を上げるときは、動いているバックテストを終えてから行ってください）。
- 版を上げるときは、デモなどデータベースを使うプロセスを止めてから、新しい版で起動し直します。

```bash
target/release/crypto-analyzer runs delete --run 12 --run 30 --yes --vacuum
```

### 容量だけを戻す

- デモ・閲覧ツールなど、データベースを使うプロセスを止めてから行います。
- 一時的に、データベースのファイルの最大 2 倍ほどの空き容量が要ります。

```bash
target/release/crypto-analyzer db vacuum
```

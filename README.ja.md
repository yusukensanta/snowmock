<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/logo-dark.svg">
    <img src="docs/assets/logo.svg" alt="snowmock" height="52">
  </picture>
</h1>

[![CI](https://github.com/yusukensanta/snowmock/actions/workflows/ci.yml/badge.svg)](https://github.com/yusukensanta/snowmock/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/yusukensanta/snowmock)](https://github.com/yusukensanta/snowmock/releases)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)

[English](README.md) | 日本語

> snowmockは、独立した非公式のプロジェクトです。Snowflake社の製品ではなく、Snowflake社との提携、後援、承認の関係もありません。

snowmockは、Rustで書いた、[Snowflake](https://www.snowflake.com)のローカルエミュレーターです。Snowflakeのドライバーのプロトコルを話すので、公式のドライバーが、変更なしで接続できます。アカウントは不要で、クレジットも消費しません。

> [!WARNING]
> **snowmockは初期のリリース（0.x）で、Snowflakeの一部だけに対応しています。** テーブル、ビュー、DML、ステージと取り込み、半構造化データ、スクリプト、多くの `SELECT` は動きます。Time Travelは、クエリと、テーブルやスキーマのクローンで動きます。トランザクションは他のセッションから分離されません。使い始める前に、[動くもの](#動くもの)を確認してください。

## クイックスタート

サーバーを起動します。

```sh
docker run --rm -p 127.0.0.1:8080:8080 ghcr.io/yusukensanta/snowmock:latest
```

公式のPythonコネクタ（`pip install snowflake-connector-python`）で接続します。

```python
import snowflake.connector

conn = snowflake.connector.connect(
    account="snowmock",
    user="me",
    password="anything",  # どんなパスワードでも受け付けます
    host="127.0.0.1",
    port=8080,
    protocol="http",
)
cur = conn.cursor()
cur.execute("CREATE DATABASE demo")
cur.execute("USE SCHEMA demo.public")
cur.execute("CREATE TABLE orders (id INT, customer VARCHAR, amount NUMBER(10,2))")
cur.execute("INSERT INTO orders VALUES (1, 'Ada', 19.99), (2, 'Ada', 5.00), (3, 'Lin', 42.50)")
cur.execute("SELECT customer, SUM(amount) FROM orders GROUP BY customer ORDER BY customer")
print(cur.fetchall())
# [('Ada', Decimal('24.99')), ('Lin', Decimal('42.50'))]
conn.close()
```

<details>
<summary>Node.js</summary>

`npm install snowflake-sdk` でドライバーを入れ、次の内容を `demo.mjs` として保存します。

```js
import snowflake from "snowflake-sdk";

const connection = snowflake.createConnection({
  account: "snowmock",
  username: "me",
  password: "anything",
  host: "127.0.0.1",
  port: 8080,
  protocol: "http",
});
await connection.connectAsync();
connection.execute({
  sqlText: "SELECT 1 + 1 AS answer",
  complete: (err, _statement, rows) => {
    console.log(err ?? rows); // [ { ANSWER: 2 } ]
    connection.destroy(() => {});
  },
});
```

</details>

<details>
<summary>Terraform</summary>

```hcl
terraform {
  required_providers {
    snowflake = {
      source = "snowflakedb/snowflake"
    }
  }
}

provider "snowflake" {
  organization_name = "SNOWMOCK"
  account_name      = "LOCAL"
  user              = "me"
  password          = "anything"
  role              = "SYSADMIN"
  host              = "127.0.0.1"
  port              = 8080
  protocol          = "http"
}

resource "snowflake_warehouse" "etl" {
  name           = "ETL"
  warehouse_size = "XSMALL"
}
```

ウェアハウス、アカウントロール、ユーザー、ロール・権限・所有権の付与は、apply、plan、destroyでテストしています。ほかのリソースは、動かないことがあります。

</details>

## ファイルを取り込む

[`clients/python/examples`](clients/python/examples) には、[CSV](clients/python/examples/load_csv.py)、[JSON](clients/python/examples/load_json.py)、[Parquet](clients/python/examples/load_parquet.py) のファイルを、`PUT`、`COPY INTO`、`SELECT` で取り込む例があります。3つとも、CIで実行しています。サーバーを起動した状態で、このリポジトリのクローンから実行します。

```sh
pip install "snowflake-connector-python[pandas]"
python clients/python/examples/load_csv.py
# [('Ada', Decimal('24.99')), ('Lin', Decimal('42.50'))]
```

## Snowflake CLI

`snow` も、ほかのクライアントと同じように接続します。`config.toml` に、次のように書きます（`snow` は、このファイルが本人だけに読めることを求めます。`chmod 600`）。

```toml
[connections.snowmock]
account = "snowmock"
user = "tester"
host = "127.0.0.1"
port = 8080          # snowmockが待ち受けるポート
protocol = "http"
```

snowmockは、どんなパスワードでも受け付けます。`SNOWFLAKE_CONNECTIONS_SNOWMOCK_PASSWORD` に何か設定してから、実行します。

```sh
snow sql -c snowmock -q "create database d; create schema d.s; create stage d.s.files"
snow stage copy -c snowmock people.csv @d.s.files
snow object list table -c snowmock --database d --schema s
```

`snow stage execute` は、ふつうのSQL文のファイルを実行できます（テンプレートが必要な `-D` の変数は、使えません）。`snow object create` は、`/api/v2` 以下のREST APIを使います。snowmockは、そのうち、このコマンドに必要な部分を提供します。対象は、データベース、スキーマ、テーブル、ビュー、ウェアハウス、ロール、内部ステージ、タスクです。Pythonパッケージの `snowflake.core` は、このAPIで、データベース、ウェアハウス、スキーマ、テーブル、ビュー、ステージ、タスク、関数、プロシージャの一覧の取得、読み取り、作成、削除ができ、ウェアハウスの一時停止、再開、使用もできます（[REST API](docs/internals/rest-api.md)）。まだ動かないもの: `BINARY` の値に対する `snow sql --format json` と `json_ext`。snowmockがJSONの結果形式で答えるため、`snow` の側で失敗します（#880）。

## 動くもの

| 領域 | 状態 |
| --- | --- |
| Pythonコネクタ（5.4.0。ファイル転送は4.8.1でも）、Node.jsドライバー | CIでテスト |
| JDBCドライバー（4.4.2） | 問い合わせ、トランザクション、ファイル転送を、CIでテスト |
| Terraformプロバイダー | ウェアハウス、アカウントロール、ユーザー、付与を、CIでテスト |
| Goドライバー（2.4.1） | 問い合わせ、エラー、ファイル転送を、CIでテスト |
| dbt（dbt-core 1.12.8、dbt-snowflake 1.12.6） | seed、ビュー、テーブル、インクリメンタルモデル（microbatchも）、スナップショット、データテストと単体テスト、`docs generate`、`clone`、`--empty`、`--sample` を、CIでテスト。`dynamic_table` とPythonモデルは、未対応 |
| Snowflake CLI（`snow` 3.36.0） | `connection`、`sql`、`stage`、`object list`、`describe`、`drop`、`create` を、CIでテスト（[上記](#snowflake-cli)） |
| SQLAlchemy（snowflake-sqlalchemy 2.1.0。pandasとAlembicも） | CoreとORMの文、リフレクション、`MergeInto`、`CopyIntoStorage`、`read_sql`/`to_sql`、マイグレーションを、CIでテスト |
| Snowpark for Python（1.60.0） | DataFrameの操作、`save_as_table`、`merge`、`update`、`delete`、`cache_result`、非同期の問い合わせ、スキーマを指定したステージの読み取り、スキーマを推論するParquet・CSV・JSONファイルの読み取り、セッションのクローズを、CIでテスト。PythonのUDFとストアドプロシージャは、断ります。`to_pandas` は、Arrow形式の結果がないため、差があります（#880）。ParquetやCSVで、列がファイルごとに異なる場合は、スキーマを推論せず、1列になります。ログに警告が出るだけです（[ノート](docs/internals/stages.md)）。ほかの不足は、#870にあります |
| ほかのクライアント | 未テスト |
| データベース、スキーマ、テーブル、ビュー、`CREATE TABLE … AS SELECT`、`LIKE`、`CLONE`、`SHOW`、`DESCRIBE`、`INFORMATION_SCHEMA` | 動く。不足あり（[ビュー](docs/internals/views-and-ctas.md)、[インフォメーションスキーマ](docs/internals/information-schema.md)） |
| 問い合わせ（結合、CTE、ウィンドウ関数、`QUALIFY`、`PIVOT`、`CONNECT BY`）、`INSERT`、`UPDATE`、`DELETE`、`MERGE` | 動く。不足あり（[MERGE](docs/internals/merge.md)、[結合](docs/internals/joins.md)） |
| 数値型、キャスト、算術、シーケンス、`AUTOINCREMENT` | 実際のアカウントと比較済み。[違い](docs/compatibility.md)は、一覧にしています |
| `VARIANT`、`OBJECT`、`ARRAY`、`FLATTEN`、`SPLIT_TO_TABLE` | 動く。不足あり。JSONは、文字列としてバインドし、`PARSE_JSON(?)` で渡します（[ノート](docs/internals/semi-structured.md)） |
| 内部ステージ: `PUT`、`GET`、両方向の `COPY INTO`、`write_pandas` | CSV、JSON、Parquet（[ノート](docs/internals/stages.md)） |
| SQLの関数とプロシージャ、Snowflake Scriptingのブロック | 動く（[スクリプト](docs/internals/scripting.md)）。JavaScript、Pythonなど、ほかの言語のものは、保存されるだけで、呼び出せません |
| トランザクション | 1つのセッションの中の `BEGIN`、`COMMIT`、`ROLLBACK`。ほかのセッションからは、コミット前の変更が見えます |
| 取り消しと時間制限 | ドライバーの取り消し、`SYSTEM$CANCEL_QUERY`、`STATEMENT_TIMEOUT_IN_SECONDS` で、文を終了できます。ただし、実行計画の作成中と、何かを変更し始めたあとは、終了できません（[ノート](docs/internals/cancel.md)） |
| ウェアハウス、ロール、ユーザー、付与 | 保存され、表示されます。ウェアハウスの上では何も動かず、権限は確認されません |
| ストリーム | テーブルの追加専用（append-only）ストリームは `SELECT` で読み取れ、書き込む文（`INSERT`、`MERGE`、`CREATE TABLE … AS` など）で消費できます。ほかのストリームは定義だけを保存します（[ノート](docs/internals/micro-partitions.md#the-log-of-added-rows)） |
| タスク、動的テーブル、マテリアライズドビュー、ポリシー | `CREATE` は成功しますが、効果はなく、読み取りも実行もできません |
| 外部ステージ（`URL`） | 定義だけです。クラウドストレージには接続しないので、そのファイルは、一覧も、取り込みも、問い合わせもできません（[決定の記録](docs/adr/0017-external-stages-are-definitions.md)） |
| Time Travel（`AT`、`BEFORE`） | クエリで、保持期間内の時刻、オフセット、ステートメントを指定できます。テーブルやスキーマの `CLONE` でも使えます。データベースのクローンとストリームの指定は未対応。テーブル、スキーマ、データベースの `UNDROP` も、保持期間内であれば動きます |
| 地理空間の型と関数（`HAVERSINE` 以外） | 未対応 |

### 対応していないものに当たったとき

snowmockにない機能のほとんどは、誤った答えを返さずに、エラーで失敗します。ドライバーは、これを、自身のSQLエラーとして表示します。エラー番号は `000013`（SQLSTATE `0A000`）で、メッセージは `is not supported by snowmock yet` で終わります。ノートとサーバーのソースでは、これを `SNOWMOCK-0001` と呼んでいます。snowmockにない関数は、`Unknown function`（`002139`）になることもあります。保存だけされる種類のオブジェクトは、`does not exist`（`002003`）になることがあります。必要だったものを、文と一緒に、[報告](https://github.com/yusukensanta/snowmock/issues/new/choose)してください。

[docs/coverage.md](docs/coverage.md) に、すべてのコマンドと関数の状態があります。[docs/compatibility.md](docs/compatibility.md) に、既知の違いが、より詳しくあります。一覧にない違いを見つけたら、[Issueを開いて](https://github.com/yusukensanta/snowmock/issues/new/choose)ください。

## インストール

**コンテナイメージ。** `ghcr.io/yusukensanta/snowmock` を、x86-64とARM64向けに公開しています。CIでは、[リリースページ](https://github.com/yusukensanta/snowmock/releases)のバージョンのタグを、`v` を除いて指定してください。新しいリリースで、結果が変わらないようにするためです。

| タグ | 内容 |
| --- | --- |
| `latest` | サーバーだけ |
| `dev` | Node.js、Python、Snowflake CLI、Terraformも入り |
| `record` | Node.jsとmitmproxyも入り。ドライバーの通信の記録用 |
| `ci` | Node.jsとPythonも入り |

**バイナリ。** [リリースページ](https://github.com/yusukensanta/snowmock/releases)から、お使いのプラットフォーム用のものをダウンロードして、`./snowmock` で実行します。接続は、同じマシンからだけ受け付けます。`--host 0.0.0.0` を付けると、ほかのマシンからも接続できます（v0.18.0までは、これが既定でした）。

**ソースから。** [Rust](https://rustup.rs) を入れた状態で、実行します。

```sh
git clone https://github.com/yusukensanta/snowmock
cd snowmock
cargo run --release -- --log-format pretty
```

## 設定

どのオプションも、フラグか環境変数で指定できます。

| フラグ | 環境変数 | 既定値 | 意味 |
| --- | --- | --- | --- |
| `--host` | `SNOWMOCK_HOST` | `127.0.0.1`（コンテナイメージでは `0.0.0.0`） | 待ち受けるアドレス |
| `--port` | `SNOWMOCK_PORT` | `8080` | 待ち受けるポート |
| `--data-dir` | `SNOWMOCK_DATA_DIR` | なし | データを保存する場所。指定しないと、すべてメモリ上にあり、終了時に失われます。1つのディレクトリは、同時に1台のサーバーだけで開いてください。2台が同時に書き込むと、`ALTER TABLE` が失われたり、同じ連番が2回払い出されたりすることがあります（[#1799](https://github.com/yusukensanta/snowmock/issues/1799)） |
| `--log` | `SNOWMOCK_LOG` | `info` | ログのフィルター。たとえば `info,snowmock_sql=debug`。`sqlparser` と `datafusion` は、デバッグの行に、文を秘密ごと出すので、名指ししないかぎり、`warn` 以下にとどまります |
| `--log-format` | `SNOWMOCK_LOG_FORMAT` | `json` | `json` か `pretty` |
| `--answer-within` | `SNOWMOCK_ANSWER_WITHIN` | `45` | まだ実行中のステートメントに、この秒数を過ぎると Snowflake と同じく「実行中」と応答します。ドライバーはその後、結果を問い合わせます |
| `--shutdown-wait` | `SNOWMOCK_SHUTDOWN_WAIT` | `8` | Ctrl-CかSIGTERMのあと、実行中の文が終わるのを待つ秒数。過ぎると、サーバーは、それらを待たずに止まります。1つのテーブルに対する `INSERT`、`UPDATE`、`DELETE`、`MERGE`、`COPY INTO` は、途中で切られても、何も変更しません。一方、スクリプト、複数テーブルへの `INSERT`、ステージへの `COPY INTO`、`REMOVE` や `PURGE = TRUE` によるファイルの削除、データベースの `CLONE` は、途中までで終わることがあります。コンテナランタイムがサーバーを強制終了するまでの時間（`docker stop` では10秒）より、短くしてください |
| `--max-staged-file-size` | `SNOWMOCK_MAX_STAGED_FILE_SIZE` | `1073741824` | ステージの、圧縮されたCSVかJSONのファイル1つ、またはParquetのファイル1つが、読み取り時に展開してよいバイト数。これを超えるファイルを読む文は、失敗します |
| `--healthcheck` | | | 動作中のサーバーの `/healthz` を `--port` で確認して、終了します。コンテナのヘルスチェック用です |

コンテナを起動し直しても、データを残すには、`/data` にボリュームをマウントします。

```sh
docker run --rm -p 127.0.0.1:8080:8080 -v snowmock-data:/data -e SNOWMOCK_DATA_DIR=/data \
  ghcr.io/yusukensanta/snowmock:latest
```

ファイルを、自分のディレクトリに置くには、それをマウントして、サーバーを自分のユーザーで実行します。

```sh
mkdir -p snowmock-data
docker run --rm -p 127.0.0.1:8080:8080 --user "$(id -u):$(id -g)" \
  -v "$PWD/snowmock-data:/data" -e SNOWMOCK_DATA_DIR=/data \
  ghcr.io/yusukensanta/snowmock:latest
```

サーバーの準備ができると、`GET /healthz` が応答します。

## セキュリティ

snowmockは、テストと学習のためのものです。どんなパスワードでも受け付け、権限も確認しません。そのため、ポートに到達できる人は、だれでも、すべてのデータを読み書きできます。バイナリは、`--host` で指定しないかぎり、`127.0.0.1` で待ち受けます（v0.18.0までは、すべてのネットワークインターフェースで待ち受けていました）。コンテナイメージは、コンテナの中の、すべてのインターフェースで待ち受けます。上の例のように、ポートは `127.0.0.1` に公開してください。機密のデータは、入れないでください。脆弱性の報告は、[SECURITY.md](SECURITY.md) を見てください。

## しくみ

snowmockは、Snowflakeの内部のしくみを学ぶための手段でも、あります。Snowflakeの3つの層に、ならっています。

- **クラウドサービス**は、SQLを解析し、カタログを、メモリかSQLiteに保持します。
- **コンピュート**は、[Apache DataFusion](https://datafusion.apache.org) で、問い合わせを実行します。
- **ストレージ**は、テーブルを、不変のParquetファイルとして書きます。Snowflakeのマイクロパーティションを、手本にしています。列の統計によって、問い合わせは、不要なファイルを読み飛ばせます。

[設計文書](docs/design.md)に、目標、クレート、各マイルストーンの状態があります。[内部のノート](docs/internals)は、領域ごとに、しくみを説明し、Snowflakeと比べています。[決定の記録](docs/adr)は、なぜ、この作りにしたかを、説明しています。

## ロードマップ

次は、誤った結果の修正と、SQLの対応範囲の拡大です。そのあと、Time Travelの残りとトランザクションの分離、アクセス制御、ウェアハウスとスケジューリング、監視と続きます。詳しくは、[設計文書](docs/design.md#milestones)にあります。1.0までは、どのリリースでも、挙動が変わることがあります。

[`registry/features.yaml`](registry/features.yaml) で、Snowflakeのコマンドと関数を、1つずつ、レベルで管理しています。L0（未対応）から、L3（Snowflakeと照合済み）までです。L3に達したものは、まだ、ありません。L0でも、実際には動く関数があり、Snowflakeとの比較の結果を、レジストリに記録しています。

## コントリビュート

snowmockとSnowflakeを比べたバグ報告は、とくに助かります。準備と進め方は、[CONTRIBUTING.md](CONTRIBUTING.md) を見てください。

## ライセンス

[Apache-2.0](LICENSE)。「Snowflake」は、Snowflake Inc.の商標です。

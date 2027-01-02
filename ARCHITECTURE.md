# 構造の規約

依存関係は、ファイル先頭の `use` を読めばわかるように書く。名前解決や型推論をしないとわからない依存を作らない。検査も `use` の行を読むだけで済ませる。

## モジュール

クレート内のモジュールは、モジュール単位で import する。1 行に 1 モジュールを書き、中身は `module::Item` で参照する。

```rust
use crate::exec::process;
use crate::hub;
use rholet_protocol::{Event, TurnId};

fn stop(hub: &hub::Hub, process: &process::ExecProcess) { /* ... */ }
```

- `use crate::a::b;` は、いつも `src/a/b.rs` を指す。`mod.rs`、インラインモジュール、`#[path]` は使わない。例外は `rholet-protocol` のルートにある `event` と `state` だけで、公開 API のパスを保つための re-export しか置かない。
- `mod child;` を書いたモジュールは、`child` に依存する。子から親は import できない。循環になる。
- ほかのクレートは、公開 API の名前を `use rholet_x::{...}` で import する。標準ライブラリと外部クレートの書き方は自由だが、関数の中に 3 階層以上のパスは書かない。
- glob import は、テストでも使わない。
- re-export は、クレートルートで公開 API を作るときだけ使う。
- クレートルート(`lib.rs`、`main.rs`)には、モジュールの宣言、公開 API、`fn main` だけを置く。ルートは子を `use` なしで参照できるので、処理を書くと依存が見えなくなる。
- 単体テストは、ファイルの末尾の `mod tests` に置く。テストは計測しないので、その後ろには何も書かない。

`plugins` の TypeScript は、同じディレクトリのモジュールを 行末の `from "./module";` で import する。`./` や `../` で始まる文字列をほかの形で書くと違反になる。

## 型

- 型の定義と inherent impl は同じファイルに置き、impl は 1 か所にまとめる。
- 状態は、それを守る型の非公開フィールドに置く。複数のファイルから同じ状態を触りたくなったら、状態を持つ型を分ける。
- 型が必要とする相手は、コンストラクターで受け取る。`rholet-session` の `Session` は、そうした型をつなぐだけで、自分の状態を持たない。

## 検査

`hk check --all` がすべて実行する。

| 規約 | 検査 |
|---|---|
| glob import | Clippy `wildcard_imports`、`enum_glob_use`。Clippy が見ないテストと `pub use` は `rholet-complexity` |
| 関数の中の長いパス | Clippy `absolute_paths` |
| ワークスペース内のパスを `use` 以外に書かない | `rholet-complexity` |
| モジュール単位の import、re-export、ルートの中身、テストの位置 | `rholet-complexity` |
| impl を 1 か所にまとめる | Clippy `multiple_inherent_impl` |
| 型の定義と impl を同じファイルに置く | `rholet-complexity` |
| ファイルとモジュールの対応 | Clippy `mod_module_files`、`inline_modules`、`rholet-complexity` |
| Cyclomatic Complexity | `bca`(big-code-analysis)。設定は `bca.toml` |
| Fan-out、循環依存、Propagation Cost | `rholet-complexity` |

`rholet-complexity` は、ソースコードを 1 行ずつ文字列として読む。構文木は作らない。規約から外れた書き方は、解釈しようとせずに違反として報告する。

## 指標

依存グラフは、宣言されたモジュールの依存関係を表す。関数の呼び出し関係ではない。

- 節はモジュール(1 ファイル)とクレート。クレートルートはモジュールに数えない。
- モジュールからの辺は、`use crate::...;`、`mod child;`、`use rholet_x::...` の行が表す。
- クレートからの辺は、`cargo metadata` が示す通常の依存先のクレートと、そのクレートの全モジュールへ伸びる。公開 API のどの名前を使ったかは区別しない。

| 指標 | 定義 | 上限 |
|---|---|---|
| Cyclomatic Complexity | 関数ごとの分岐の数 + 1。クロージャは別の関数として数える。`?` は数えず、`??` と `?.` は数える | 15 |
| Fan-out | モジュールが直接依存するモジュールとクレートの数 | 14 |
| 循環依存 | 互いに到達できる節の組 | 0 |
| Propagation Cost | 配布するクレートのモジュールが、自分を含めて到達できるモジュールの割合の平均 | 0.21 |

テストはどの指標にも含めない。上限に例外は設けず、`bca: suppress` も無効にしている。上限を超えたら、まず責務の分け方を見直す。値を下げるためだけに、関数やファイルを分けたり、型や依存を隠したりしない。

## 検査ではわからないこと

次の依存は `use` に現れないので、グラフにも入らない。レビューで確かめる。

- import していない型の値を、フィールドや戻り値から受け取って使う依存。`session.hub.commit(...)` は、`hub` を import しなくても書ける。
- トレイトの実装を通した依存。`Session` は `HostOps` として `Plugins` に渡るが、`Plugins` は `Session` を知らない。
- マクロの展開結果、TypeScript の、パスを計算して渡す `import()`、実行時に名前で選ぶプラグインの操作。

行を読むだけなので、次の限界もある。

- 文字列リテラルの中の `crate::` なども違反として報告する。
- 型の別名を通した inherent impl は、定義と別のファイルにあっても見つけられない。
- 状態が非公開か、責務の分け方が適切かは判定しない。

# Rholet

> [!WARNING]
> **この README.md は絶対に編集禁止です。**

Rholet（CLI 名 `rh`）は、Rust と QuickJS を組み合わせたローカルファーストのコーディングエージェントです。設計の中心にあるのは、**1 セッションにつき 1 プロセス、接続する UI はゼロ個でも複数でもよい**という原則です。

たとえば、TUI と Neovim で同じセッションの進捗をリアルタイムに確認できます。途中で TUI が落ちてもエージェントは作業を続け、再接続した UI は現在の状態を復元できます。

## インストール

macOS（Apple Silicon）と Linux（x86_64、arm64）で動きます。`target` は環境に合わせて `aarch64-apple-darwin`、`x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl` から選びます。
Linux では CA 証明書も必要です。Debian や Ubuntu の最小構成では `ca-certificates` を入れてください。

```sh
target=aarch64-apple-darwin
curl -fsSL "https://github.com/LiCHT-77/rholet/releases/latest/download/rholet-$target.tar.gz" | tar xz
mkdir -p ~/.local/bin
install "rholet-$target/rh" ~/.local/bin/
```

Nix では `nix run github:LiCHT-77/rholet` で起動できます。

## 使い始める

次のどれかでモデルのプロバイダーに接続します。

- Anthropic: 環境変数 `ANTHROPIC_API_KEY` を設定する
- OpenAI: 環境変数 `OPENAI_API_KEY` を設定する
- ChatGPT のプラン: `rh login chatgpt` でサインインする

作業するディレクトリで `rh` を実行すると、セッションが始まります。`/models` で使えるモデルを確認し、`/model プロバイダー/モデル名` で選びます。既定のモデルは `~/.config/rholet/config.json` に書きます。

```json
{ "model": "プロバイダー/モデル名" }
```

`rh attach` で直近のセッションに戻り、`rh run "プロンプト"` で TUI を開かずに実行します。ほかのコマンドは `rh --help` で確認できます。

## データの扱い

会話履歴、設定、ログ、認証情報は端末内に保存します。会話と、エージェントが読んだファイルやコマンドの出力は、選んだモデルのプロバイダーに送信します。設定した MCP サーバーや追加したプラグインも、それぞれの接続先にデータを送ることがあります。Rholet の開発者にデータを送る機能はありません。

`rh login chatgpt` は、アカウントの識別子、メールアドレス、トークンを `~/.local/state/rholet` に保存し、サインインとモデルの利用に使います。`rh logout chatgpt` はトークンを削除します。アカウントの識別子とメールアドレスは、次回のサインインのために残ります。

## 設計思想

### セッションが実行状態を持つ

Rex のように、実行プロセスと UI の寿命を切り離します。各セッションは独立した OS プロセスとして動作し、会話履歴、ツールの実行状態、承認待ち、プラグインの状態を管理します。全セッションの実行を中央の常駐プロセスに集約せず、障害の影響をセッション内にとどめます。

UI が管理するのは、入力途中のテキストやスクロール位置など、各クライアント固有の状態です。最後の UI が切断されてもセッションは終了せず、承認が必要な操作は回答が届くまで保留します。

### すべてのクライアントに同じ公開 API を提供する

Neovim のように、外部から RPC で操作できる設計にします。公式 TUI、エディタ、スクリプト、他のエージェントは同じ公開 API を利用します。公式 TUI 専用の操作経路は設けません。

状態の変化は構造化されたイベントとして配信します。各 UI は現在の状態とイベントをもとに独自の表示を組み立てます。低速なクライアントがエージェントの実行や他の UI への配信を妨げないようにします。

### コアを小さく保ち、標準機能も交換可能にする

Pi のミニマルなコアと、DeepSeek Harness（DSH）の「Everything is a Plugin」を取り入れます。Rust のコアはセッションの管理、通信、イベント配信、プラグインの実行基盤を担います。

LLM プロバイダー、ツール、エージェントループの振る舞い、コンテキスト管理、権限ポリシー、サブエージェント、コマンド、フック、外部連携はプラグインとして交換・無効化・拡張できる設計にします。公式プラグインも原則として外部プラグインと同じ公開 API を使います。

### セッションごとの負荷を抑える

各プロセスに QuickJS を組み込み、必要な拡張だけを読み込みます。TypeScript と JavaScript から専用のホスト API を利用できるようにし、Node.js、Bun、Deno のインストールを不要にします。Node.js との完全な互換性は対象外です。

性能は新規セッションの起動時間、セッションあたりのメモリ使用量、アイドル時の CPU 使用率、複数 UI 接続時の応答性で評価します。

### ローカルで完結する実行基盤

設定、履歴、プラグインはユーザーの端末で管理します。セッションの起動や管理に Rholet 専用のクラウドサービスやアカウントを要求しません。macOS と Linux を対象とし、ヘッドレス環境でも使える単一バイナリでの配布を目指します。Unix の流儀に沿って、CLI は他のツールやスクリプトと組み合わせられるようにします。

## 技術選定

| 領域 | 採用技術 |
| --- | --- |
| コア・ビルド | Rust、Cargo Workspace |
| 非同期処理・HTTP | Tokio、reqwest |
| CLI・ログ | clap、tracing |
| シリアライズ | Serde、serde_json |
| プラグイン実行環境 | QuickJS、rquickjs |
| プラグイン開発 | TypeScript、JavaScript、ES Modules、TypeScript SDK |
| TypeScript 変換 | Oxc |
| プラグイン配布 | Git、ローカルファイル |
| ローカル通信 | Unix Domain Socket |
| 操作・イベント配信 | JSON-RPC 2.0、JSON-RPC Notifications |
| リモート接続 | WebSocket、SSH |
| セッション履歴 | JSONL |
| セッション索引・メタデータ | SQLite、rusqlite |
| 設定・保存先 | JSON、XDG Base Directory Specification |
| 公式 TUI | Rust、Ratatui、Crossterm、公開 RPC API |

## ライセンス

[MIT](LICENSE-MIT) と [Apache-2.0](LICENSE-APACHE) のどちらかを選べます。

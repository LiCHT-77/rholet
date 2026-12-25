# rholet と他コーディングエージェントハーネスのベンチマーク比較

`report.html` は同じ内容をグラフ付きで表示する自己完結HTMLです。生データは `data/` 配下のJSONに入っています。

測定日: 2026-12-25  
環境: この Devin VM (Linux x86_64)、同一マシン、同一ローカルmock LLM

## 結論

この測定条件では、rholet は起動時間・1ターン完了時間・メモリ・CPUの全てで最も軽量でした。

- 1ターン完了時間: rholet 164ms。次点の Codex 545ms、Claude Code 596msで、rholet は約3.3〜3.6倍高速でした。
- ターン中ピークメモリ: rholet 31.7MiB。Claude/Codex/Piは145〜158MiBで約4.6〜5.0倍、OpenCodeは881MiBで約27.8倍でした。
- ターン中CPU: rholet 60ms。Claude 350ms、Codex 580ms、Pi 870ms、OpenCode 6,900msでした。
- TUIアイドルCPU: rholetは0%。OpenCode 1.19.6の既定TUIだけは、この環境では常時1コア相当（約104〜143%）を消費しました。
- 実運用ではLLM本体の応答時間が支配的になるため、この差は主に「ハーネス固有の起動/初期化/描画/永続化オーバーヘッド」として読むべきです。

## 対象バージョン

| ハーネス | バージョン | 実行形態 |
|---|---:|---|
| rholet | 0.1.0 (PR #7 branch) | Rust + QuickJS |
| OpenAI Codex CLI | 0.180.0 | Rust/native + Node wrapper |
| Claude Code | 2.1.358 | native/binary |
| Pi | 0.73.1 | Node.js |
| Gemini CLI | 0.74.1 | Node.js |
| OpenCode | 1.19.6 | Bun bundled binary |
| Aider | 0.86.2 | Python |

## CLI起動時間 (`--version`)

n=10、中央値です。

| ハーネス | 中央値 |
|---|---:|
| rholet | 5ms |
| Claude Code | 12ms |
| Codex CLI | 57ms |
| OpenCode | 446ms |
| Pi | 690ms |
| Aider | 692ms |
| Gemini CLI | 1,775ms |

## ローカルmock LLMでの1ターン完了時間

`say hi` に対してmock LLMが即座に `ok` を返す構成で、プロセス起動から最終出力・終了までを測定しました。各ハーネス2回warmup後、n=10です。

| ハーネス | 中央値 | p90 | rholet比 |
|---|---:|---:|---:|
| rholet | 0.164s | 0.187s | 1.0x |
| Codex CLI | 0.545s | 0.603s | 3.3x |
| Claude Code | 0.596s | 0.646s | 3.6x |
| Pi | 0.911s | 1.029s | 5.5x |
| Gemini CLI | 1.741s | 1.850s | 10.6x |
| OpenCode | 2.206s | 2.521s | 13.4x |
| Aider | 4.061s | 4.770s | 24.7x |

## ターン中のリソース使用量

mock LLMの応答を2.5秒遅らせ、待機中を含むプロセスツリーを30ms間隔で採取しました。メモリはPSSのピーク、CPUはプロセスツリー全体の累積CPUです。各3回の中央値です。

| ハーネス | ピークメモリ (PSS) | CPU | ピークプロセス数 | rholetメモリ比 |
|---|---:|---:|---:|---:|
| rholet | 31.7MiB | 60ms | 2 | 1.0x |
| Claude Code | 145.8MiB | 350ms | 1 | 4.6x |
| Pi | 152.1MiB | 870ms | 1 | 4.8x |
| Codex CLI | 158.0MiB | 580ms | 5 | 5.0x |
| Aider | 242.2MiB | 4,630ms | 1 | 7.6x |
| Gemini CLI | 375.6MiB | 2,020ms | 3 | 11.9x |
| OpenCode | 881.3MiB | 6,900ms | 1 | 27.8x |

rholetの2プロセスはTUI/CLI側とセッションプロセスです。他ハーネスはアーキテクチャが異なるため、プロセス数ではなくプロセスツリー合計を比較しています。

## TUIアイドル時の目測

120x40のPTYでTUIを起動し、起動後の無入力状態を3〜5秒測定しました。1〜2回の観測なので参考値です。

| ハーネス | メモリ (PSS) | idle CPU | プロセス数 | 備考 |
|---|---:|---:|---:|---|
| rholet | 18.2MiB | 0.0% | 2 | TUI + session |
| Claude Code | 122.9MiB | 0.3% | 1 | |
| Pi | 147.2MiB | 0.0% | 1 | |
| Aider | 199.1MiB | 0.0% | 1 | |
| Codex CLI | 289.6MiB | 0.0% | 3 | 起動時warningあり |
| Gemini CLI | 416.4MiB | 0.0% | 2 | |
| OpenCode | 1,238→1,887MiB | 104〜143% | 1 | 約8秒後と約50秒後の観測。`/update`通知表示あり |

OpenCodeの数値はこのバージョン・既定TUI・このPTY環境での観測です。少なくとも今回の条件では、アイドル描画だけで1コア相当を継続消費し、メモリも起動後しばらく増えて約1.9GiBで頭打ちになる挙動でした。再測定や上流issue確認をする価値があります。

## 測定方法と公平性の注意

- 実LLM APIは使っていません。全ハーネスをlocalhostのmock LLMに接続し、モデル応答時間・課金・ネットワーク遅延を除外しました。
- rholet/Pi/OpenCode/AiderはOpenAI Chat Completions互換、CodexはResponses API互換、Claude CodeはAnthropic Messages互換、Gemini CLIはGemini API互換のmockを使いました。ワイヤ形式は各ハーネスの標準に合わせているため完全に同一ではありませんが、意味内容は同一です。
- 実APIキーがない環境でも再現できるよう、各種endpoint/base URLをlocalhostへ向けました。Gemini CLIは `GOOGLE_GEMINI_BASE_URL` と `security.auth.selectedType` 設定が必要でした。
- 履歴や認証情報の影響を避けるため、各実行は分離したHOME/XDG/作業ディレクトリで行いました。そのため初回キャッシュ構築コストを含み、日常的なwarm stateより若干不利な可能性があります。
- モデル性能・編集品質・ツール実行の正しさは比較していません。あくまでハーネスの速度とリソース使用量です。
- OpenCodeのメモリ/CPUは目立って悪いため、設定ミスやバージョン固有問題の可能性もあります。ただし、`--pure`でも1ターン時間はほぼ変わらず、`/usr/bin/time -v`でも高CPU・高RSSを確認しました。

## 収録ファイル

- `report.html`: グラフ付きの自己完結HTMLレポート
- `data/harness-benchmark-results.json`: 起動時間・1ターン時間・初回リソース測定
- `data/harness-resource-repeats.json`: リソース測定の反復データ
- `data/gemini-benchmark.json`: Gemini CLIの追加測定
- `data/interactive-idle-results.json`: TUIアイドル測定

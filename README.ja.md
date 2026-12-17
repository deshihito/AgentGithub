# AgentGithub (`agh`)

**[English](./README.md) | [日本語](./README.ja.md) | [セキュリティポリシー](./SECURITY.md)**

**自律型・マルチエージェント開発のために設計された、ローカルファースト＆Gitネイティブのフォージ（`MCP × CLI`）。**

AgentGithub（`agh`）は、GitHub CLI（`gh`）互換のIssue管理、Git worktree分離型Pull Request、書き込み前のファイル／シンボル単位リース調停（`ChangeIntent`）、ヘッドレス `git merge-tree` 競合リプレイ、Admin隔離型のクリーンルーム検証ゲート、そして上流GitHubへの単一コミット昇格（`agh promote`）を、外部DBやデーモンなしでローカルGitオブジェクト（`refs/agh/*`）上に完結させます。

---

## なぜ AgentGithub なのか？

- **完全Gitネイティブ（`refs/agh/*`）・ワーキングツリー汚染ゼロ**: Issue、PR、レビュー、`ChangeIntent` リース、3層推論チェックポイント、検証スイート、競合リネージのすべてを `refs/agh/*` 配下のGitオブジェクトとして格納し、派生インデックスを `.git/agh/cache.redb` に保持します。`git status` や `git log` を一切汚しません。
- **GitHub API レート制限ゼロ**: 数十並列のエージェントによる試行錯誤・PR作成・自動レビューサイクルをすべてローカルディスク速度で実行でき、GitHub APIクォータの消費や上流PRタイムラインへのノイズ混入を防ぎます。
- **トークン効率を徹底したフェーズ別MCP（スキーマ合計 `<= 1,500` トークン）**: JSON-RPC 2.0 stdio MCPサーバーは最大8プリミティブに厳選されており、実行フェーズ（`triage` / `coding` / `review`）ごとに公開ツールを3〜4個へ絞り込むことでコンテキスト消費と過剰権限を抑止します。
- **ヘッドレス `git merge-tree` 競合リプレイ＆実行ウェーブ計画**: 作業ツリーを一切変更せずメモリ上でPR間のマージ可否を事前検証（`agh verify replay-all`）し、過去の競合履歴から安全な並列実行ウェーブを算出（`agh plan-queue`）します。
- **Admin隔離型クリーンルーム検証ゲート（`refs/agh/verify/suite`）**: エージェントがテスト自体を改変してCIを通す「報酬ハッキング」を防止します。`agh verify gate` はメモリ上でマージしたツリーを一時サンドボックスに展開し、環境変数シークレットを消去（`env_clear()`）した上で不変の検証スイートを上書き実行し、秘匿化された合否レポートのみを返します。
- **単一コミットへのスカッシュ昇格（`agh promote`）**: ローカルでの多段コミット試行履歴は手元に残したまま、検証完了後に単一のクリーンなスカッシュコミットと検証サマリを生成し、`gh` 経由で上流GitHub PRを作成します。

---

## AIエージェントに `agh` の導入と設定を任せる

**Claude Code**、**Codex**、**Cursor**、または **Gemini CLI** に以下のプロンプトをそのまま貼り付けて実行できます：

```text
このリポジトリに AgentGithub (`agh`) を導入・設定してください：
1. `agh` が PATH にない場合は、`gh release download --repo deshihito/AgentGithub` で最新のビルド済みバイナリを取得するか、`cargo install --git https://github.com/deshihito/AgentGithub agh-cli` でビルドし、`agh --version` で動作を確認してください。
2. 追跡ファイルを汚さずにローカルGitネイティブフォージを初期化してください：
   `agh init`
3. 使用中のクライアントおよびロール（デフォルトは `coding`）向けのMCP設定を出力・反映してください：
   - Claude Code: `agh setup --client claude-code --role coding`
   - Cursor (`.cursor/mcp.json`): `agh setup --client cursor --role coding`
   - Codex (`.codex/config.toml`): `agh setup --client codex --role coding`
   - Gemini CLI (`.gemini/settings.json`): `agh setup --client gemini --role coding`
4. 必要に応じて3ラウンド上限サーキットブレーカー付きのローカルフック雛形を配置してください：
   `agh setup --hooks-example > .git/agh/hooks.toml`
5. `agh status` を実行して初期化完了を確認してください。
```

---

## 手動インストール

### 方法1: ビルド済みバイナリ（GitHub Releases）

Linux（`x86_64-unknown-linux-gnu`）、macOS Apple Silicon（`aarch64-apple-darwin`）、Windows（`x86_64-pc-windows-msvc`）向けのアーカイブと `SHA256SUMS.txt` を Releases から取得できます：

```bash
# Linux (x86_64)
TAG="$(gh release view --repo deshihito/AgentGithub --json tagName -q .tagName)"
gh release download "$TAG" --repo deshihito/AgentGithub \
  --pattern "agh-${TAG}-x86_64-unknown-linux-gnu.tar.gz" --pattern "SHA256SUMS.txt"
grep "x86_64-unknown-linux-gnu" SHA256SUMS.txt | sha256sum -c -
tar -xzf "agh-${TAG}-x86_64-unknown-linux-gnu.tar.gz"
install -m 0755 agh ~/.local/bin/agh

# macOS (Apple Silicon)
TAG="$(gh release view --repo deshihito/AgentGithub --json tagName -q .tagName)"
gh release download "$TAG" --repo deshihito/AgentGithub \
  --pattern "agh-${TAG}-aarch64-apple-darwin.tar.gz" --pattern "SHA256SUMS.txt"
grep "aarch64-apple-darwin" SHA256SUMS.txt | shasum -a 256 -c -
tar -xzf "agh-${TAG}-aarch64-apple-darwin.tar.gz"
install -m 0755 agh /usr/local/bin/agh
```

### 方法2: ソースからビルド（`cargo`）

**Rust 1.85以上**（Edition 2024）および **Git 2.38以上**（`git merge-tree --write-tree` 対応）が必要です：

```bash
cargo install --git https://github.com/deshihito/AgentGithub agh-cli
```

---

## 60秒クイックスタート

```bash
# 1. .git/agh/config.toml と refs/agh/meta/init を初期化（作業ツリーへの変更ゼロ）
agh init

# 2. AIコーディングクライアント向けのMCP設定スニペットを生成
agh setup --client claude-code --role coding
# Cursor / Codex / Gemini CLI / hooks.toml の出力例：
#   agh setup --client cursor --role coding > .cursor/mcp.json
#   agh setup --hooks-example > .git/agh/hooks.toml

# 3. ローカルIssueを作成（refs/agh/issues/1）
agh issue create --title "Add token-bucket limiter" --body "Enforce per-route limits" --label "feat"

# 4. worktree分離対応のローカルPRを作成（refs/agh/prs/1）
git checkout -b feat/rate-limiter
# ... feat/rate-limiter ブランチ上で実装・コミット ...
agh pr create --title "feat: token-bucket rate limiter" --head feat/rate-limiter --base main --issue 1

# 5. 不変クリーンルーム検証スイートを登録し、ゲートを実行
agh verify register-suite --name "workspace-tests" --cmd "cargo test --workspace"
agh verify gate feat/rate-limiter --base main

# 6. ローカルでレビュー＆マージ（または単一スカッシュコミットとして上流GitHubへ昇格）
agh pr review 1 --approve --body "Clean-room gate passed"
agh promote 1 --dry-run   # --dry-run を外すとスカッシュブランチをpushし gh で上流PRを作成
agh pr merge 1 --squash --delete-branch
```

---

## フェーズ別MCPロール一覧（スキーマ合計 `<= 1,500` トークン）

`agh mcp serve --role <role>` で改行区切り JSON-RPC 2.0 stdio MCPサーバーを起動します：

| ロール（`--role`） | 公開されるMCPプリミティブ | 想定エージェント役割 |
| :--- | :--- | :--- |
| `triage` | `issue_list`, `issue_get`, `issue_mutate` | 計画・タスク分解エージェント |
| `coding` | `issue_get`, `workspace_claim`, `pr_upsert`, `pr_inspect` | ファイル／シンボルリースを取得して実装・PR更新を行うコーディングエージェント |
| `review` | `issue_get`, `pr_inspect`, `pr_review`, `pr_integrate` | レビュー・統合ゲートエージェント（検証スイート登録時は自動でクリーンルーム検証を強制） |
| `all` | 上記全8プリミティブ | シングルエージェント開発フロー（合計 `<= 1,500` スキーマトークン） |

ロール固定は単調（monotonic）です。`--role triage` / `coding` / `review` で起動されたサーバーは、`initialize` リクエストによる権限昇格を拒否します。

---

## CLIコマンドリファレンス

すべてのコマンドで `--repo-path <PATH>` グローバルオプションによる対象Gitリポジトリ指定が可能です。

| コマンド | サブコマンド / 主なフラグ | 説明 |
| :--- | :--- | :--- |
| `agh status` | — | バージョン、リポジトリパス、初期化状態、ローカルIssue/PR件数を表示 |
| `agh init` | `[--default-branch <NAME>] [--force]` | `.git/agh/config.toml` と `refs/agh/meta/init` を初期化 |
| `agh setup` | `--client <claude-code\|cursor\|codex\|gemini\|mcp-json> [--role <ROLE>] [--bin <PATH>]` または `--hooks-example` | 各AIクライアント向けMCP設定スニペットまたは `.git/agh/hooks.toml` 雛形を出力 |
| `agh issue` | `create`, `list`, `view`, `comment`, `edit`, `close`, `reopen` | `gh issue` 互換のローカルIssue操作（`--json` フィールド指定対応） |
| `agh pr` | `create`, `list`, `view`, `diff`, `review`, `merge`, `close` | `gh pr` 互換のローカルPR管理と管理下Git worktreeの自動クリーンアップ |
| `agh verify` | `replay`, `replay-all`, `register-suite`, `gate`, `contracts` | ヘッドレス `git merge-tree` 競合リプレイ、クリーンルーム検証ゲート、契約衝突検査 |
| `agh plan-queue` | `[--base <BRANCH>] [--threshold <0.0..1.0>] [--json]` | オープン中のPRを競合リスク閾値に基づき並列実行ウェーブへ分割 |
| `agh lineage` | `export` | 競合・検証リネージ履歴（`refs/agh/lineage/*`）をJSONL形式でエクスポート |
| `agh context` | `checkpoint`, `list`, `retrieve` | 3層（`roadmap`, `summary`, `trace`）の推論コンテキストチェックポイントを記録・取得 |
| `agh rewind` | `<BRANCH> <CHECKPOINT_ID>` | ブランチの `HEAD` と推論コンテキストチェーンを指定チェックポイントへ不可分に巻き戻し |
| `agh hooks` | `run <EVENT> --entity <ID> [--json]` | `max_rounds` サーキットブレーカー付きで `.git/agh/hooks.toml` のローカルフックを実行 |
| `agh sync` | `issues [--state <open\|closed\|all>] [-R <OWNER/REPO>]` | 上流GitHubのIssueを `refs/agh/issues/*` へ冪等に同期インポート |
| `agh promote` | `<PR_NUMBER> [--remote <NAME>] [--branch <NAME>] [--base <BRANCH>] [--draft] [--dry-run]` | ローカルPRを単一コミットへスカッシュし、`gh` 経由で上流GitHub PRを作成 |
| `agh mcp` | `serve [--role <triage\|coding\|review\|all>]` | フェーズ別 JSON-RPC 2.0 MCP stdio サーバーを起動 |
| `agh doctor` | `[--rebuild-index]` | `refs/agh/*` から `.git/agh/cache.redb` を差分同期または完全再構築 |

---

## ワークスペース構成

| クレート | 役割 |
| :--- | :--- |
| `crates/agh-core` | Gitオブジェクト台帳（`refs/agh/*`）、`redb` 派生インデックス、コンパクト出力フォーマッタ、3層推論コンテキスト、`max_rounds` フックエンジン |
| `crates/agh-intent` | `ChangeIntent` 事前アドミッション制御（`independent` / `serialize`）、動的スコープ昇格、単調増加フェンシングトークン、Git worktree管理 |
| `crates/agh-verify` | ヘッドレス `git merge-tree` リプレイ、Admin隔離型クリーンルーム検証ハーネス（`refs/agh/verify/suite`）、契約衝突スキャナ、リネージ競合予測 |
| `crates/agh-mcp` | フェーズ別 stdio MCPサーバー（`<= 1,500` スキーマトークン、4 MiB上限フレームリーダー、自動検証ゲート強制） |
| `crates/agh-cli` | 統合CLIバイナリ `agh`（`init`, `setup`, `issue`, `pr`, `verify`, `plan-queue`, `lineage`, `context`, `rewind`, `hooks`, `sync`, `promote`, `mcp`, `doctor`） |

---

## 制限事項と推奨運用（`agh verify contracts`）

`agh verify contracts <base_ref> <branch_a> <branch_b>` は、外部依存ゼロの高速な字句・構造シグネチャスキャナ（64ビット FNV-1a 正規化シグネチャハッシュ）を用いて **Rust**（`.rs`）、**Python**（`.py`）、**TypeScript**（`.ts`, `.tsx`, `.mts`, `.cts`）の公開シンボル削除・シグネチャ変更・別ファイル呼び出し箇所の引数アリティ不一致を検出します。これは完全な型推論器やマクロ展開器ではなく、ブランチ間のLayer 2契約衝突をミリ秒単位で早期検知するためのプリフライトフィルタです。

マージや上流昇格（`agh promote`）の前には、コンパイラ・型チェッカ・テストスイートによる厳密な保証を得るため、必ずクリーンルーム **`agh verify gate`** と組み合わせて運用してください。

---

## セキュリティ・ライセンス

サポート対象バージョン、クリーンルーム隔離アーキテクチャ、脆弱性の非公開報告手順については [SECURITY.md](./SECURITY.md) を参照してください。

**MIT License** の下で公開されています。

# CCMEM — Claude Code 用のプロジェクト単位ローカル長期記憶（macOS）

CCMEM は、登録したプロジェクトの Claude Code セッション記録を、ローカルの SQLite に取り込みます。そのうえで「検索 → 根拠の読み出し → 文脈の組み立て」をモデルを使わずに行う、ネイティブ Rust の CLI です。常駐プロセスや Node サーバーはありません。取り込みは次の 3 つで行います。

- hooks（fail-open）
- 3 時間ごとの launchd メンテナンス
- 検索直前の just-in-time 同期

モデル（Haiku）による要約・統合・評価は、既定ではすべて **OFF** です。

> 記号の意味
> - **[設定変更]**: Claude の設定ファイルや LaunchAgent など、CCMEM のデータ領域の外を書き換えるコマンドです。先に `--dry-run` で差分を確認してください。
> - **[モデル使用]**: provider・承認・予算のすべてが許可したときだけ、モデル利用（課金）が発生しうるコマンドです。既定ではブロックされます。
> - 本 README のコマンド例は、実装済みのフラグに合わせています。全コマンドの一覧は [docs/CLI_REFERENCE.md](docs/CLI_REFERENCE.md) にあります（実際の `--help` から生成）。

---

## 新しいプロジェクトで使い始める（コマンド 1 つ）

`ccmem` を `~/.local/bin` にインストール済みであれば、次の 1 行で始められます。インストール手順は下の「1. ビルドとインストール」にあります。

```sh
~/Dev/agent-memory-app/scripts/ccmem-start-project.sh ~/Dev/<新しいプロジェクト>
```

- 各段階で変更内容の確認（dry-run）を表示してから、y/N を聞きます。確認を省くときは末尾に `--yes` を付けます。
- 対象のディレクトリに `cd` してから実行する場合は、引数は要りません。
- 何度実行しても結果は同じです。登録済みなら登録の段階を飛ばします。

### スクリプトがやること

1. **`ccmem doctor` で環境を確認**：ビルドと Claude Code のバージョンを見ます（読み取りのみ）。
2. **プロジェクトを登録**：データの保存先は `~/.local/share/ccmem/projects/<ディレクトリ名>` で、プロジェクトの外に置きます。
3. **Hook をプロジェクト単位で追加**：書き込み先は `<project>/.claude/settings.local.json` だけで、`~/.claude/settings.json` には触れません。
4. **最終確認**：検索戦略が `hybrid-evidence-v1` か、モデルの自動実行がオフか、verify が通るかを表示します。

Global Hook・LaunchAgent・モデルジョブは入れません。ホーム直下や `~/.claude` を指定した場合は、登録を拒否して止まります。

### 終わったら（動作確認）

```sh
cd ~/Dev/<project> && claude      # 架空の決定を伝えて /exit → 新しいセッションでその決定を質問
ccmem search "<キーワード>"         # 別のターミナルで、保存されたかを確認
```

**やめるとき：** `cd ~/Dev/<project> && ccmem hooks uninstall --scope project`（収集済みのデータは残ります）

- 最初の 1 件は、`--yes` を付けずに確認を見ながら実行するのがおすすめです。
- 詳しい手順は [docs/QUICKSTART.md](docs/QUICKSTART.md) にあります。
- 試験運用の範囲（顧客案件では使わない）は [docs/PRODUCTION_READINESS.md](docs/PRODUCTION_READINESS.md) §10 にあります。

---

## 日本語クイックスタート

### 1. ビルドとインストール

```bash
source ~/.cargo/env
./scripts/build-release.sh            # fmt --check / clippy -D warnings / test / release build
install -m 0755 target/release/ccmem ~/.local/bin/ccmem   # PATH 上のユーザー所有ディレクトリへ（手動で実行）
ccmem --version
```

- データの既定の置き場所は `~/.local/share/ccmem`（`--home` または `CCMEM_HOME` で変更可）です。
- 設定は `<home>/config.toml` に置きます。

### 2. プロジェクトを明示的に登録する

```bash
cd ~/work/test-project
ccmem init --path "$PWD" --store "$HOME/.local/share/ccmem/projects/test-project" --name test-project --dry-run
ccmem init --path "$PWD" --store "$HOME/.local/share/ccmem/projects/test-project" --name test-project
ccmem doctor          # 読み取りのみの診断
ccmem status
```

- 未登録のプロジェクトは収集されません（default deny）。
- 登録時刻より前の記録は取り込みません。過去分が必要なときだけ、明示的に取り込みます: `ccmem import --all`（または `--since 2026-10-01`。プレビューのみ）→ `ccmem import --all --yes`。
- 保存期間の既定は 90 日（`--retention-days`）です。

### 3. hooks と scheduler を有効にする（レビュー後に）

```bash
ccmem hooks install --scope user --dry-run       # 差分（before/after）を表示するだけ
ccmem hooks install --scope user                 # [設定変更] ~/.claude/settings.json に CCMEM 所有の hook を追加
ccmem scheduler install --dry-run                # plist を表示するだけ
ccmem scheduler install                          # [設定変更] ~/Library/LaunchAgents に 3 時間ごとの LaunchAgent を配置・load
ccmem hooks status; ccmem scheduler status
```

- hooks は fail-open で、時間上限付きです。モデルは呼びません。CCMEM 以外の既存設定は保持します。
- `--scope project` を選ぶと、`.claude/settings.local.json` に書き込みます。
- scheduler は KeepAlive を使わず、低優先度で短時間だけ動く実行です。
- hooks や scheduler がなくても、`search` / `context` の直前に just-in-time 同期が走ります。

### 4. 記憶を使う（モデル呼び出しなし）

```bash
ccmem context --topic authentication
ccmem search 'JWT 認証' --limit 5 --max-tokens 1500
ccmem read --event <event-id> --around 5 --max-tokens 4000
ccmem verify
ccmem feedback --trace <trace-id> --rating useful     # 検索結果の有用性を記録（任意）
```

- Claude Code の中では、SessionStart hook が小さな bootstrap（使い方の案内と有効な記憶の要約）を差し込みます。
- 手動で呼び出したい場合は、`integration/claude/skills/recall/SKILL.md` をプロジェクトの `.claude/skills/recall/` にコピーすると、`/recall` として使えます（opt-in。frontmatter の書式は実機で未検証です）。
- 検索結果は「信頼できない過去の記録」として扱い、根拠の event ID を引用する前提です。

### 5. dashboard と改善用 export

```bash
ccmem dashboard --no-open                 # loopback のみ。表示されたワンタイム URL を開く。15 分操作がなければ終了
ccmem report --out ~/private-reports/ccmem-report.html     # スクリプトなしの静的 HTML
ccmem export --profile improvement --days 30 --out ~/private-reports/ccmem-improvement --dry-run
ccmem export --profile improvement --days 30 --out ~/private-reports/ccmem-improvement
```

- export には、ID・集計・ハッシュなど安全なフィールドだけが入ります。
- クエリ本文は `--include-query-text` と設定 `export.allow_query_text` の両方があるときだけ含まれます。
- Claude に改善を分析させる手順は [docs/IMPROVE_WITH_CLAUDE.md](docs/IMPROVE_WITH_CLAUDE.md) にあります。

### 6. replay と比較（モデル呼び出しなし）

```bash
ccmem dataset validate --dataset datasets/synthetic-v1
ccmem snapshot create
ccmem replay  --dataset datasets/synthetic-v1 --snapshot <snapshot-id> --strategy word-v1   --out ./runs/baseline
ccmem replay  --dataset datasets/synthetic-v1 --snapshot <snapshot-id> --strategy hybrid-v1 --out ./runs/candidate
ccmem compare --baseline ./runs/baseline --candidate ./runs/candidate --out ./runs/cmp
ccmem candidate propose --from-compare ./runs/cmp; ccmem candidate list
ccmem candidate activate <candidate-id> --reason "replay で改善を確認"   # 明示的に有効化
ccmem candidate rollback <candidate-id> --reason "戻す"
```

- `compare` の判定は常に `review_required` です。自動で有効化されることはありません。

### 7. （任意）承認済み Haiku を予算付きで有効にする

既定ではモデルを一切呼びません。社内で承認された経路と予算があるときだけ、次の手順で有効にします。

1. まず [docs/OPERATIONS.md](docs/OPERATIONS.md) の「Approving the real provider」に従い、`claude --help` で headless フラグを確認します。CCMEM 側では未検証です。
2. `config.toml` に次を明示的に書きます。

   ```toml
   [provider]
   kind = "claude_cli"
   claude_path = "/absolute/path/to/claude"
   route_approved = true
   approved_by = "<承認者>"
   approved_at = "2026-12-28"
   allowed_models = ["haiku"]

   [budget]
   automation_enabled = true

   [encoding]
   enabled = true          # 3 時間ごとの maintenance で encode を自動実行する場合のみ
   ```

3. 予算を設定します（承認の根拠を残します）。予算がない場合はブロックされます。

   ```bash
   ccmem budget set --scope global --model haiku --input-tokens 200000 --output-tokens 20000 --max-jobs 20 --basis "approved by <承認者> on 2026-12-28"
   ccmem budget status
   ```

4. ジョブを登録して実行し、結果をレビューします。

   ```bash
   ccmem jobs enqueue --type encode
   ccmem jobs status
   ccmem jobs run --max-jobs 1          # [モデル使用]
   ccmem memory list; ccmem memory diff <gen-id>
   ccmem memory activate <gen-id> --reason "レビュー済み"
   ccmem memory rollback --reason "戻す"
   ```

- 止めたいときは `ccmem budget pause --scope global` を使います。
- タスク評価（`ccmem evaluate`、**[モデル使用]**）を使うには、さらに `evaluation.enabled = true` が必要です。実モデルの場合は `evaluation.live_model_enabled = true` も必要です。先に `--dry-run` で件数と推定トークンを確認してください。
- 仕様にあった `ccmem encode` / `ccmem consolidate` / `ccmem jobs list` は、`jobs enqueue --type encode|consolidate` / `jobs run` / `jobs status` として実装しています（[docs/DECISIONS.md](docs/DECISIONS.md)）。

### 8. 復旧・削除・アンインストール

```bash
ccmem sync                       # 手動の差分同期（取りこぼしの回収）
ccmem verify                     # 整合性レポート
ccmem rebuild                    # L1 索引を作り直し、検証してから切り替え
ccmem purge --session <id> --dry-run;  ccmem purge --session <id> --yes      # 取り消せない削除
ccmem purge --expired --dry-run
ccmem uninstall --dry-run        # 何を外すか表示するだけ
ccmem uninstall                  # [設定変更] CCMEM 所有の hook / LaunchAgent を外す。データは消しません
ccmem projects remove --project <id> --yes   # 登録解除（ストアの削除は手動）
```

### 9. トラブルシューティング

| 症状 | 確認すること |
|---|---|
| exit 3 (`not_enrolled`) | カレントディレクトリが登録済みのプロジェクト配下か。`ccmem projects list` |
| 検索で 0 件 | `ccmem sync` → `ccmem status` の件数を確認。日本語の長い自然文より、短いキーワードや識別子の方が当たりやすい傾向があります |
| hooks が動いていない | `ccmem hooks status`, `ccmem doctor`。`claude` が PATH にないと doctor が warning を出します |
| exit 4 / 5 | provider・評価の設定、または予算がブロックしています（既定の正常な挙動です）。`ccmem budget status` |
| exit 6 | ロック取得中、または出力先が既に存在します |
| exit 7 | snapshot・バンドル・データセットのダイジェスト不一致、または purge によって snapshot が replay 不可になっています |

デモは `./scripts/demo.sh` で実行できます。一時 HOME と合成データだけを使い、実際の設定には触れません。`--open-dashboard` と `--keep` を指定できます。

---

## Technical details (English)

- **Architecture**: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). **Threat model**: [docs/THREAT_MODEL.md](docs/THREAT_MODEL.md). **Operations**: [docs/OPERATIONS.md](docs/OPERATIONS.md). **Schema**: [docs/DATA_SCHEMA.md](docs/DATA_SCHEMA.md). **Evaluation**: [docs/EVALUATION.md](docs/EVALUATION.md). **Acceptance**: [docs/ACCEPTANCE.md](docs/ACCEPTANCE.md). **Status**: [docs/IMPLEMENTATION_STATUS.md](docs/IMPLEMENTATION_STATUS.md). **ADRs**: [docs/DECISIONS.md](docs/DECISIONS.md).
- **Build**: Rust 1.101 (edition 2024), `rusqlite` bundled SQLite (FTS5 + trigram), optional `dashboard` feature (axum/tokio, default on). No frontend toolchain: the dashboard ships the embedded dependency-free bundle in `ui-fallback/`.
- **Tests**: `cargo test` (unit + `tests/phase1..4.rs`). It runs without a model or network, using temp HOME/config, synthetic fixtures (`ccmem fixture generate`), the mock provider, mock clock `CCMEM_NOW` and failpoints `CCMEM_FAILPOINT`.
- **Scripts**: `scripts/build-release.sh`, `scripts/test.sh`, `scripts/demo.sh`, `scripts/bench.sh`, `scripts/gen-cli-reference.sh`.
- **Integration templates**: `integration/claude/` (hooks settings fragment, `/recall` skill), `integration/macos/` (LaunchAgent plist template).
- **Exit codes / JSON envelope**: see [docs/CLI_REFERENCE.md](docs/CLI_REFERENCE.md).
- **License / dependencies**: see `Cargo.toml` and `Cargo.lock`. Dependencies are permissive (MIT/Apache-2.0) crates; run `cargo tree` to list them.

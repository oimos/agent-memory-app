# Quick Start — 新しい開発プロジェクトで CCMEM を使い始める

pilot で検証した構成に合わせています（`docs/PRODUCTION_READINESS.md` §9–10）。
- hook はプロジェクト単位で入れます。
- モデルジョブ・Haiku・Global Hook・LaunchAgent はオフのままです。
- 試験運用の対象は、顧客データを含まない自分の開発プロジェクトに限ります。

## 最短手順（§1〜3 をまとめて実行）

```sh
~/Dev/agent-memory-app/scripts/ccmem-start-project.sh ~/Dev/<project>   # 各段階で dry-run を表示し、y/N で確認
```

- `--yes` を付けると確認を省きます。
- 何度実行しても同じ状態になります（登録済みなら init は省きます）。
- 終わったら §4 の動作確認をしてください。

## 0. 前提

- macOS、Claude Code 2.1.335 以上（Interrupt hook に必要。検証は 2.1.358）。
- `ccmem` は `~/.local/bin/ccmem` にインストール済みとします（README §1）。
- 次のコマンドで確認します。`build ok` と `claude_version ok` が出れば問題ありません。

```sh
ccmem --version
ccmem doctor
```

## 1. プロジェクトを登録する

```sh
P=~/Dev/<project>            # 対象プロジェクト
N=<project>                  # 表示名
cd "$P"
ccmem init --path "$PWD" --store "$HOME/.local/share/ccmem/projects/$N" --name "$N" --dry-run
ccmem init --path "$PWD" --store "$HOME/.local/share/ccmem/projects/$N" --name "$N"
ccmem status
```

- `--store` は必須です。プロジェクトの外の、自分だけが読める場所を指定します。
- 登録より前の会話は取り込みません。過去分が必要なときは `ccmem import --all` で内容を確認してから、`--yes` を付けて取り込みます。
- 保存期間の既定は 90 日です（`--retention-days`）。

## 2. hook をプロジェクト単位で入れる

```sh
ccmem hooks install --scope project --dry-run   # .claude/settings.local.json への差分を確認
ccmem hooks install --scope project
ccmem hooks status                              # Interrupt を含む各 hook が present
```

- 書き込み先は `"$P/.claude/settings.local.json"` だけで、`~/.claude/settings.json` は変更しません。
- hook はモデルを呼びません。失敗しても Claude Code は止まらず（fail-open）、時間の上限があります。
- hook がない場合でも、検索の直前に同期が走ります。

## 3. 検索戦略を確認する

```sh
ccmem config show | rg strategy                 # hybrid-evidence-v1 であること
```

- 古い `config.toml` で `strategy = "hybrid-v1"` が固定されている場合は、その行を `hybrid-evidence-v1` に変えます。
- 変える前に `config.toml` をバックアップしてください。

## 4. 動作確認（1 分）

1. `cd "$P" && claude` で起動し、架空の決定を伝えてから `/exit` します。
   例: `決定: キャッシュキーは cache_key_v9 にします。理由: v8 は衝突するため。`
2. 新しいセッションで、`キャッシュキーはどれに決めましたっけ？理由も` と聞きます。
3. 別のターミナルで、次を確認します。

```sh
cd "$P"
ccmem --json search cache_key_v9 | jq -r '.data.hits[] | [.rank,.event_id,.kind,.evidence] | @tsv'
ccmem --json verify | jq '.data.ok'             # true
ccmem --json status | jq '.data | {events, open_gaps, pending_bytes_estimate}'
```

合格の目安:
- 2 のセッションが `ccmem search` を自分で呼び、v9 と理由を答えます。
- 元の発言が 1 位で、1 件だけです。
- verify は `true` です。

## 5. 日々の確認

| 目的 | コマンド |
|---|---|
| 状態 | `ccmem status` / `ccmem doctor` |
| 画面で見る | `ccmem dashboard`（ループバックのみ、読み取り専用） |
| 改善用の集計 | `ccmem export --profile improvement --out <新しいパス> --dry-run` → `--yes` |

- export には本文・クエリ文・パスは入りません。

## 6. やめるとき

```sh
cd "$P"
ccmem hooks uninstall --scope project --dry-run && ccmem hooks uninstall --scope project
```

- 収集したデータは残ります。削除するときは `ccmem purge` を使います（README §8）。

## 使わないもの（試験運用中）

- `--scope user`（Global Hook）
- `ccmem scheduler install`（LaunchAgent。手順は PRODUCTION_READINESS §10.6）
- Haiku や encode などのモデルジョブ
- 顧客案件のプロジェクト

#!/usr/bin/env python3
"""Deterministic synthetic corpus shaped like a ~3-month Claude Code dev project.

All content is synthetic. The corpus reproduces the shapes seen in the 2026-12-28 pilot:
ts-less header lines, original decisions, restatements, assistant acknowledgments
(some duplicated across sessions), away_summary recaps, earlier retrieval sessions
(question -> compound `ccmem search` command -> JSON result echoing the decision ->
answer built from it -> recap), real tool observations, and a large volume of ordinary
dev-work noise that reuses the same Japanese vocabulary.

Usage:
  gen_corpus.py --home H --root R --dataset D [--days 90] [--sessions-per-day 5] [--seed 7]

Writes transcripts to H/.claude/projects/<encoded R>/<sid>.jsonl and a dataset
(manifest.json + cases.jsonl, splits dev / held_out) to D. Labels are record uuids.
Held-out topics and queries were written before any evaluation run and are not used to
tune weights.
"""
import argparse
import json
import os
import random
import re
from datetime import datetime, timedelta, timezone

START = datetime(2026, 10, 1, 0, 0, tzinfo=timezone.utc)
AS_OF = "2027-01-05T00:00:00Z"
PROJECT_ID = "eval-pilot-shaped"

# ---------------------------------------------------------------- topics
# Each topic: identifier, decision (with rationale), restatement, question asked later,
# assistant acknowledgment, answer built from retrieval, optional observation, queries.
DEV_TOPICS = [
    dict(key="price", ident="price_cents_v3",
         decision="在庫管理システムでは、DB移行後に価格カラムをprice_cents_v3に変更した。旧カラムは移行前の価格を保持しているため、集計には使用しないこと。",
         restate="念のため再確認: 在庫管理の価格は price_cents_v3 を正とし、旧カラムは集計に使わない方針で確定です。",
         question="在庫管理の価格カラムって何に変わったんだっけ？",
         ack="了解しました。今後の集計では price_cents_v3 を使用し、旧カラムは使いません。",
         answer="記録によると、価格カラムは price_cents_v3 に変更済みで、旧カラムは集計に使わない決定です。",
         obs=("rg -n price_cents src/inventory", "src/inventory/report.rs:41:    let total: i64 = rows.iter().map(|r| r.price_cents_v3).sum();\nsrc/inventory/model.rs:12:    pub price_cents_v3: i64,"),
         queries=[("price_cents_v3", "code_identifier", "mixed", True, "D"),
                  ("価格カラムを変更した理由", "japanese_short", "ja", True, "D"),
                  ("price_cents_v3 旧カラム 集計", "mixed_language", "mixed", False, "D")]),
    dict(key="auth", ident="AUTH_TIMEOUT_MS",
         decision="認証のタイムアウトは AUTH_TIMEOUT_MS=45000 に変更する。モバイル回線だと30秒では再試行が多発したため。",
         restate=None,
         question="認証タイムアウトの値、最終的にいくつにしたっけ？",
         ack="承知しました。AUTH_TIMEOUT_MS を 45000 に更新します。",
         answer="CCMEM の記録では AUTH_TIMEOUT_MS は 45000 で、理由はモバイル回線での再試行多発です。",
         obs=("rg -n AUTH_TIMEOUT_MS config", "config/auth.env:3:AUTH_TIMEOUT_MS=45000"),
         queries=[("AUTH_TIMEOUT_MS", "code_identifier", "en", True, "D"),
                  ("認証 タイムアウト 変更 理由", "japanese_short", "ja", False, "D"),
                  ("AUTH_TIMEOUT_MS の現在値", "mixed_language", "mixed", False, "DO")]),
    dict(key="queue", ident="invoice-events-v2",
         decision="請求イベントのキューは invoice-events-v2 に切り替える。v1 は順序保証がないので、新しい consumer は v2 だけを購読すること。",
         restate="改めて: 請求イベントの consumer は invoice-events-v2 のみ購読、v1 は新規利用禁止です。",
         question="請求イベントのキュー、どっちを購読するんだっけ？",
         ack="了解です。consumer の購読先を invoice-events-v2 に変更します。",
         answer="記録によると、新しい consumer は invoice-events-v2 のみを購読する決定でした。",
         obs=None,
         queries=[("invoice-events-v2", "code_identifier", "en", True, "D"),
                  ("請求イベント キュー 順序保証", "japanese_short", "ja", False, "D")]),
    dict(key="pool", ident="pg_pool_size",
         decision="DB接続プールは pg_pool_size=40 にする。ピーク時に接続待ちが2秒を超えていたため。",
         restate=None,
         question="DB接続プールのサイズ、いくつに決めたっけ？",
         ack="pg_pool_size を 40 に変更しました。",
         answer="記録上、pg_pool_size は 40 に決定済みです（ピーク時の接続待ち対策）。",
         obs=("cat config/db.toml", "[database]\nurl = \"postgres://app@db/app\"\npg_pool_size = 40\nstatement_timeout_ms = 5000"),
         queries=[("pg_pool_size", "code_identifier", "en", True, "D"),
                  ("DB接続プールの設定値", "japanese_short", "ja", False, "DO"),
                  ("pg_pool_size 接続待ち", "mixed_language", "mixed", False, "D")]),
    dict(key="flag", ident="enable_bulk_export",
         decision="一括エクスポートは feature flag enable_bulk_export で段階リリースする。最初は社内テナントだけで有効化。",
         restate=None,
         question="一括エクスポートのリリース方法ってどうするんだっけ？",
         ack="了解しました。enable_bulk_export を追加し、社内テナントのみ有効にします。",
         answer="記録では enable_bulk_export による段階リリースで、まず社内テナントのみです。",
         obs=None,
         queries=[("enable_bulk_export", "code_identifier", "en", True, "D"),
                  ("一括エクスポート 段階リリース", "japanese_short", "ja", False, "D")]),
    dict(key="cron", ident="nightly_reindex",
         decision="夜間の再インデックス nightly_reindex は 02:30 JST に移動する。01:00 はバックアップと重なるため。",
         restate="確認: nightly_reindex は 02:30 JST 実行で確定。",
         question="再インデックスのジョブ時刻、何時にしたっけ？",
         ack="nightly_reindex のスケジュールを 02:30 JST に変更します。",
         answer="記録によると nightly_reindex は 02:30 JST（バックアップとの重複回避）です。",
         obs=("crontab -l", "30 2 * * * /opt/app/bin/nightly_reindex --tz Asia/Tokyo\n0 1 * * * /opt/app/bin/backup"),
         queries=[("nightly_reindex", "code_identifier", "en", True, "D"),
                  ("再インデックス 時刻 バックアップ", "japanese_short", "ja", False, "D")]),
    dict(key="idem", ident="X-Idem-Key",
         decision="決済APIの冪等キーは X-Idem-Key ヘッダで受け取る。リトライ時の二重課金を防ぐため。",
         restate=None,
         question="決済APIの冪等キーってどのヘッダだっけ？",
         ack="了解です。X-Idem-Key ヘッダを必須にします。",
         answer="記録上、冪等キーは X-Idem-Key ヘッダで受ける決定です。",
         obs=None,
         queries=[("X-Idem-Key", "code_identifier", "en", True, "D"),
                  ("二重課金 冪等キー", "japanese_short", "ja", False, "D")]),
    dict(key="upload", ident="max_upload_mb",
         decision="アップロード上限は max_upload_mb=25 とする。CDN の制限が 32MB なので余裕を持たせた。",
         restate=None,
         question="アップロード上限って何MBにしたっけ？",
         ack="max_upload_mb を 25 に設定しました。",
         answer="記録では max_upload_mb は 25 で、CDN 制限 32MB に対する余裕です。",
         obs=None,
         queries=[("max_upload_mb", "code_identifier", "en", True, "D"),
                  ("アップロード上限 CDN", "japanese_short", "ja", False, "D")]),
]

HELD_OUT_TOPICS = [
    dict(key="logs", ident="LOG_SAMPLING_RATE",
         decision="ログ転送コストが月予算を超えたので、LOG_SAMPLING_RATE を 0.1 に下げることにした。エラーログは常に全量送る。",
         restate=None,
         question="ログのサンプリング率、どうなったんだっけ？",
         ack="LOG_SAMPLING_RATE=0.1 に変更し、エラーログは除外対象にしました。",
         answer="記録によると LOG_SAMPLING_RATE は 0.1、エラーログは全量送信です。",
         obs=None,
         queries=[("LOG_SAMPLING_RATE", "code_identifier", "en", True, "D"),
                  ("ログ転送コスト サンプリング", "japanese_short", "ja", False, "D"),
                  ("エラーログは全量", "japanese_short", "ja", False, "D")]),
    dict(key="tz", ident="user_tz",
         decision="未設定ユーザーのタイムゾーン既定値は user_tz=Asia/Tokyo にします。日付がずれるという問い合わせが多かったので。",
         restate=None,
         question="タイムゾーンの既定値ってどうしたっけ？",
         ack="user_tz の既定値を Asia/Tokyo にしました。",
         answer="CCMEM によると user_tz の既定値は Asia/Tokyo です。",
         obs=None,
         queries=[("user_tz", "code_identifier", "en", True, "D"),
                  ("タイムゾーン 既定値 問い合わせ", "japanese_short", "ja", False, "D")]),
    dict(key="part", ident="orders_2026q4",
         decision="注文テーブルは四半期ごとのパーティションにする。最初のパーティションは orders_2026q4。古い注文の検索が遅すぎるため。",
         restate=None,
         question="注文テーブルの分割ってどうする話だったっけ？",
         ack="orders_2026q4 から四半期パーティションを作成します。",
         answer="記録上、注文テーブルは四半期パーティション（orders_2026q4 から）です。",
         obs=("psql -c '\\d+ orders'", "Partitioned table \"public.orders\"\nPartition key: RANGE (created_at)\nPartitions: orders_2026q4 FOR VALUES FROM ('2026-10-01') TO ('2027-01-01')"),
         queries=[("orders_2026q4", "code_identifier", "en", True, "DO"),
                  ("注文テーブル パーティション", "japanese_short", "ja", False, "DO")]),
    dict(key="retry", ident="retry_backoff_ms",
         decision="外部APIのリトライは retry_backoff_ms=800 の指数バックオフ、最大5回まで。決済代行のレート制限に当たっていたため。",
         restate=None,
         question="外部APIのリトライ設定ってどうなってた？",
         ack="retry_backoff_ms=800、最大5回の指数バックオフに変更しました。",
         answer="記録では retry_backoff_ms=800、最大5回の指数バックオフです。",
         obs=("./scripts/metrics.sh payment_gateway --since 7d", "payment_gateway timeout_rate before=3.1% after=0.4% (retry_backoff_ms=800, max_retries=5)\nrate_limited_responses before=1824 after=37"),
         queries=[("retry_backoff_ms", "code_identifier", "en", True, "D"),
                  ("リトライ 指数バックオフ 最大回数", "japanese_short", "ja", False, "D"),
                  ("リトライ変更後のタイムアウト率", "multi_evidence", "ja", True, "O")]),
    dict(key="sku", ident="sku_code",
         decision="商品コードは sku_code（英数12桁）に統一する。JAN コードは別カラム jan_code に残す。",
         restate="再確認です: 商品の主キー的なコードは sku_code、JAN は jan_code で別管理。",
         question="商品コードの扱い、どう決めたっけ？",
         ack="sku_code に統一し、jan_code を別カラムとして追加します。",
         answer="記録によると商品コードは sku_code に統一、JAN は jan_code です。",
         obs=None,
         queries=[("sku_code", "code_identifier", "en", True, "D"),
                  ("JANコード 別カラム", "japanese_short", "ja", False, "D")]),
]

# Observation-only cases: the evidence is a tool error, user statements around it are vague.
OBS_CASES = [
    dict(split="dev", cmd="./scripts/migrate.sh up", err="ERROR: relation \"stock_snapshots\" does not exist (SQLSTATE 42P01)\nmigration 0042_stock_rollup failed",
         user="マイグレーションがまた失敗した。見てもらえる？", query="stock_snapshots 42P01", task="long_tool_output", lang="en"),
    dict(split="held_out", cmd="cargo build --release", err="error[E0277]: the trait bound `InvoiceId: serde::Serialize` is not satisfied\n  --> src/billing/invoice.rs:88:10",
         user="リリースビルドが通らない", query="InvoiceId Serialize E0277", task="long_tool_output", lang="en"),
]

MODULES = ["auth", "billing", "inventory", "orders", "search", "notify", "export", "gateway", "scheduler", "reports"]
JP_TASKS = ["{m} のテストが落ちているので直して", "{m} の在庫画面で価格表示が崩れる", "{m} の集計バッチが遅い原因を調べて", "{m} のログが多すぎる", "{m} のリファクタリングをお願い",
            "{m} のエラーハンドリングを見直したい", "{m} のタイムアウトが発生している", "{m} のカラム名を整理したい", "{m} の設定値を確認して", "{m} の移行スクリプトをレビューして",
            "{m} の API ドキュメントを更新して", "CI で {m} だけ失敗する", "{m} のキュー処理を確認して", "{m} の DB インデックスを見直して"]
EN_TASKS = ["fix the flaky test in {m}", "add pagination to {m} list endpoint", "why is {m} slow on cold start", "rename the {m} config keys", "bump dependencies for {m}"]
ASSIST = ["{m} を確認しました。原因は {f} の境界条件です。修正案を出します。", "テストを追加して {f} を修正しました。cargo test は通っています。", "{m} の {f} を読みました。設定値の読み込み順が原因のようです。",
          "Updated {f} in {m}; all tests pass.", "{f} のカラム参照を整理しました。集計結果は変わりません。", "{m} のタイムアウト設定を確認しましたが、今回の不具合とは無関係でした。",
          "移行スクリプトを確認しました。{f} にロールバック手順を追記しました。", "在庫の価格表示は {f} のフォーマット処理が原因でした。"]
FUNCS = ["parse_row", "load_config", "build_query", "render_price", "apply_discount", "flush_batch", "retry_send", "verify_token", "compute_totals", "map_status"]
CMDS = ["cargo test -p {m}", "rg -n {f} src/{m}", "git diff --stat", "cargo clippy -p {m}", "sed -n 1,80p src/{m}/mod.rs", "ls src/{m}"]


def enc(root):
    return re.sub(r"[^A-Za-z0-9]", "-", root)


class Session:
    def __init__(self, sid, cwd, start, rng):
        self.sid, self.cwd, self.t, self.rng, self.n = sid, cwd, start, rng, 0
        self.lines = [json.dumps(h, ensure_ascii=False) for h in (
            {"type": "last-prompt", "leafUuid": "00000000-0000-0000-0000-000000000000", "sessionId": sid},
            {"type": "mode", "mode": "normal", "sessionId": sid},
            {"type": "permission-mode", "permissionMode": "auto", "sessionId": sid},
            {"type": "api-request-route", "provider": "customEndpoint", "credential": "token", "sessionId": sid})]

    def add(self, rec):
        self.n += 1
        self.t += timedelta(seconds=self.rng.randint(4, 90))
        uid = f"{self.sid}-r{self.n:04d}"
        rec.update({"uuid": uid, "sessionId": self.sid, "cwd": self.cwd, "version": "2.1.358",
                    "timestamp": self.t.strftime("%Y-%m-%dT%H:%M:%S.") + f"{self.t.microsecond // 1000:03d}Z"})
        self.lines.append(json.dumps(rec, ensure_ascii=False))
        return uid

    def user(self, text):
        return self.add({"type": "user", "message": {"role": "user", "content": text}, "origin": {"kind": "human"}, "promptSource": "typed"})

    def assistant(self, text):
        return self.add({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}})

    def tool(self, cmd, out, err=False):
        tid = f"toolu_{self.sid[-6:]}_{self.n:04d}"
        a = self.add({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "tool_use", "id": tid, "name": "Bash", "input": {"command": cmd, "description": "run"}}]}})
        b = self.add({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": tid, "content": out, "is_error": err}]}})
        return a, b

    def recap(self, text):
        return self.add({"type": "system", "subtype": "away_summary", "isMeta": True, "content": text})

    def filler(self, turns):
        r = self.rng
        for _ in range(turns):
            m, f = r.choice(MODULES), r.choice(FUNCS)
            self.user(r.choice(JP_TASKS if r.random() < 0.8 else EN_TASKS).format(m=m, f=f))
            for _ in range(r.randint(1, 4)):
                out_lines = [f"src/{m}/{r.choice(FUNCS)}.rs:{r.randint(1, 400)}: {r.choice(FUNCS)}({r.randint(0, 9999)})" for _ in range(r.randint(3, 40))]
                if r.random() < 0.15:
                    out_lines.append(f"test {m}::{f} ... FAILED\nthread panicked at src/{m}/lib.rs:{r.randint(1, 300)}")
                self.tool(r.choice(CMDS).format(m=m, f=f), "\n".join(out_lines), err=r.random() < 0.05)
            self.assistant(r.choice(ASSIST).format(m=m, f=f))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--home", required=True)
    ap.add_argument("--root", required=True)
    ap.add_argument("--dataset", required=True)
    ap.add_argument("--days", type=int, default=90)
    ap.add_argument("--sessions-per-day", type=int, default=5)
    ap.add_argument("--seed", type=int, default=7)
    a = ap.parse_args()
    rng = random.Random(a.seed)
    root = os.path.realpath(a.root)
    pdir = os.path.join(a.home, ".claude", "projects", enc(root))
    os.makedirs(pdir, exist_ok=True)

    sessions = {}  # day -> list of Session
    sid_n = [0]

    def new_session(day, hour=None):
        sid_n[0] += 1
        start = START + timedelta(days=day, hours=hour if hour is not None else rng.randint(0, 12), minutes=rng.randint(0, 59))
        s = Session(f"sess-{sid_n[0]:04d}-{rng.getrandbits(32):08x}", root, start, rng)
        sessions.setdefault(day, []).append(s)
        return s

    roles = {}  # uuid -> role, for noise accounting (not used by ccmem)
    cases = []
    false_excl = []  # (query, decision session id, acceptable uuids)
    topics = [(t, "dev") for t in DEV_TOPICS] + [(t, "held_out") for t in HELD_OUT_TOPICS]
    for i, (t, split) in enumerate(topics):
        d = 3 + i * 6  # decisions spread over the period
        s = new_session(d, hour=1)
        s.filler(rng.randint(1, 3))
        D = s.user(t["decision"])
        roles[D] = "decision"
        roles[s.assistant(t["ack"])] = "ack"
        O = None
        if t["obs"]:
            u, O = s.tool(*t["obs"])
            roles[u], roles[O] = "obs_command", "observation"
        roles[s.recap(f"Recap: ユーザーは{t['ident']}に関する方針を決定した。{t['decision'][:40]}…")] = "recap"
        s.filler(rng.randint(2, 4))  # later turns in the same session
        labels = {"D": [D], "O": [O] if O else []}
        if t["restate"]:
            s2 = new_session(d + 2)
            s2.filler(1)
            labels["D"].append(s2.user(t["restate"]))
            roles[labels["D"][-1]] = "restatement"
            roles[s2.assistant(t["ack"])] = "ack_duplicate"
            s2.filler(1)
        # An earlier retrieval session: question, compound ccmem call, echoed result, answer, recap.
        s3 = new_session(d + 4)
        s3.filler(1)
        roles[s3.user(t["question"])] = "question"
        u, r = s3.tool(f"cd {root} && ccmem search \"{t['ident']}\" --limit 5 | jq '.data.hits[].snippet'", json.dumps([t["decision"], t["ack"]], ensure_ascii=False))
        roles[u], roles[r] = "ccmem_command", "ccmem_result"
        roles[s3.assistant(t["answer"])] = "retrieval_answer"
        roles[s3.recap(f"Recap: CCMEM で {t['ident']} の決定を確認し、ユーザーに回答した。")] = "recap"
        s3.filler(1)
        for qi, (q, task, lang, crit, lab) in enumerate(t["queries"]):
            group = [u for k in lab for u in labels[k]]
            cases.append({"schema_version": 1, "case_id": f"{t['key']}-{qi + 1:02d}", "split": split, "project_id": PROJECT_ID, "as_of": AS_OF, "query": q,
                          "task_type": task, "label_source": "human_curated_synthetic", "relevant_groups": [group], "critical": crit, "language": lang,
                          "variant_group": t["key"]})
        false_excl.append({"split": split, "query": t["ident"], "session_id": s.sid, "relevant": labels["D"]})
    for j, oc in enumerate(OBS_CASES):
        s = new_session(10 + j * 30)
        s.filler(1)
        roles[s.user(oc["user"])] = "vague_statement"
        _, E = s.tool(oc["cmd"], oc["err"], err=True)
        roles[E] = "observation"
        s.assistant("エラー内容を確認しました。原因を調べます。")
        s.filler(1)
        cases.append({"schema_version": 1, "case_id": f"obs-{j + 1:02d}", "split": oc["split"], "project_id": PROJECT_ID, "as_of": AS_OF, "query": oc["query"],
                      "task_type": oc["task"], "label_source": "human_curated_synthetic", "relevant_groups": [[E]], "critical": True, "language": oc["lang"],
                      "variant_group": f"obs{j}"})
    # Ordinary dev work: fill every day up to sessions-per-day.
    for day in range(a.days):
        while len(sessions.get(day, [])) < a.sessions_per_day:
            new_session(day).filler(rng.randint(8, 40))
    n_rec = 0
    for day, ss in sessions.items():
        for s in ss:
            with open(os.path.join(pdir, f"{s.sid}.jsonl"), "w") as f:
                f.write("\n".join(s.lines) + "\n")
            n_rec += len(s.lines)
    os.makedirs(a.dataset, exist_ok=True)
    with open(os.path.join(a.dataset, "cases.jsonl"), "w") as f:
        for c in cases:
            f.write(json.dumps(c, ensure_ascii=False) + "\n")
    with open(os.path.join(a.dataset, "manifest.json"), "w") as f:
        json.dump({"schema_version": 1, "dataset_id": "pilot-shaped-v1", "version": "1.0.0", "project_id": PROJECT_ID, "created_at": "2026-12-28T00:00:00Z",
                   "cases_file": "cases.jsonl", "label_source": "human_curated_synthetic", "sensitivity": "synthetic",
                   "description": f"gen_corpus.py seed={a.seed} days={a.days} sessions_per_day={a.sessions_per_day}. Pilot-shaped synthetic corpus.",
                   "limitations": ["Synthetic; vocabulary and noise are template-generated.", "Labels are record uuids of this generator run; changing seed/size invalidates them."]},
                  f, ensure_ascii=False, indent=2)
    aux = os.path.join(os.path.dirname(os.path.abspath(a.dataset)), "aux")
    os.makedirs(aux, exist_ok=True)
    with open(os.path.join(aux, "false_exclusion.json"), "w") as f:
        json.dump(false_excl, f, ensure_ascii=False, indent=1)
    with open(os.path.join(aux, "roles.json"), "w") as f:
        json.dump(roles, f, ensure_ascii=False)
    print(json.dumps({"sessions": sum(len(v) for v in sessions.values()), "records": n_rec, "cases": len(cases),
                      "dev": sum(c["split"] == "dev" for c in cases), "held_out": sum(c["split"] == "held_out" for c in cases)}))


if __name__ == "__main__":
    main()

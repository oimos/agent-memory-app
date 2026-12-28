corpus: {'sessions': 450, 'records': 71716, 'cases': 33, 'dev': 20, 'held_out': 13}

## old
- initial_sync: wall 10.41s cpu 8.10s rss 32.2MiB rc=0
- noop_sync: wall 0.11s cpu 0.04s rss 14.6MiB rc=0
- rebuild: wall 5.92s cpu 5.62s rss 83.6MiB rc=0
- counts: {'raw_records': 69916, 'events': 69916, 'search_docs': 70532, 'internal': 0} store 339.8MiB
- search default [dev] n=20 hit=0.650 mrr=0.393 primary@1=0.300 noise=0.616 returned=4.30 tokens=729 p50=97ms p95=160ms cpu=48ms rss=24.2MiB critical_miss=['price-02', 'queue-01', 'pool-01', 'idem-01', 'upload-01']
- search default [held_out] n=13 hit=0.538 mrr=0.314 primary@1=0.154 noise=0.647 returned=3.92 tokens=670 p50=75ms p95=146ms cpu=40ms rss=19.0MiB critical_miss=['logs-01', 'tz-01', 'retry-01', 'retry-03', 'sku-01']
- false exclusion: found 5/13 with the decision session as caller
- replay hybrid-v1: {"overall": {"cases_total": {"value": 33, "denominator": 33}, "cases_unavailable": {"value": 0, "denominator": 33}, "cases_error": {"value": 0, "denominator": 33}, "hit_at_k": {"value": 0.606061, "denominator": 33}, "recall_at_k": {"value": 0.606061, "denominator": 33}, "weighted_recall_at_k": {"value": 0.606061, "denominator": 33}, "all_required_at_k": {"value": 0.606061, "denominator": 33}, "precision_at_k": {"value": 0.139394, "denominator": 33}, "mrr_at_k": {"value": 0.361616, "denominator": 33}, "critical_hit_at_k": {"value": 0.411765, "denominator": 17}, "unanswerable_returned_any_rate":

## new
- initial_sync: wall 10.25s cpu 8.03s rss 32.6MiB rc=0
- noop_sync: wall 0.12s cpu 0.05s rss 21.0MiB rc=0
- rebuild: wall 3.93s cpu 3.79s rss 23.7MiB rc=0
- counts: {'raw_records': 71716, 'events': 71716, 'search_docs': 70532, 'internal': 26} store 272.6MiB
- search default [dev] n=20 hit=1.000 mrr=1.000 primary@1=1.000 noise=0.316 returned=4.75 tokens=857 p50=103ms p95=185ms cpu=48ms rss=23.3MiB critical_miss=[]
- search default [held_out] n=13 hit=0.923 mrr=0.923 primary@1=0.923 noise=0.356 returned=4.54 tokens=829 p50=88ms p95=112ms cpu=41ms rss=24.4MiB critical_miss=['retry-03']
- false exclusion: found 13/13 with the decision session as caller
- replay hybrid-v1: {"overall": {"cases_total": {"value": 33, "denominator": 33}, "cases_unavailable": {"value": 0, "denominator": 33}, "cases_error": {"value": 0, "denominator": 33}, "hit_at_k": {"value": 0.969697, "denominator": 33}, "recall_at_k": {"value": 0.969697, "denominator": 33}, "weighted_recall_at_k": {"value": 0.969697, "denominator": 33}, "all_required_at_k": {"value": 0.969697, "denominator": 33}, "precision_at_k": {"value": 0.248485, "denominator": 33}, "mrr_at_k": {"value": 0.767677, "denominator": 33}, "critical_hit_at_k": {"value": 0.941176, "denominator": 17}, "unanswerable_returned_any_rate":
- replay hybrid-evidence-v1: {"overall": {"cases_total": {"value": 33, "denominator": 33}, "cases_unavailable": {"value": 0, "denominator": 33}, "cases_error": {"value": 0, "denominator": 33}, "hit_at_k": {"value": 0.969697, "denominator": 33}, "recall_at_k": {"value": 0.969697, "denominator": 33}, "weighted_recall_at_k": {"value": 0.969697, "denominator": 33}, "all_required_at_k": {"value": 0.969697, "denominator": 33}, "precision_at_k": {"value": 0.254545, "denominator": 33}, "mrr_at_k": {"value": 0.969697, "denominator": 33}, "critical_hit_at_k": {"value": 0.941176, "denominator": 17}, "unanswerable_returned_any_rate":

## upgrade
- rebuild: wall 3.95s cpu 3.80s rss 22.0MiB rc=0
- counts: {'raw_records': 69916, 'events': 69916, 'search_docs': 70532, 'internal': 26} store 339.8MiB
- search default [dev] n=20 hit=1.000 mrr=1.000 primary@1=1.000 noise=0.316 returned=4.75 tokens=857 p50=105ms p95=177ms cpu=46ms rss=22.7MiB critical_miss=[]
- search default [held_out] n=13 hit=0.923 mrr=0.923 primary@1=0.923 noise=0.356 returned=4.54 tokens=829 p50=90ms p95=107ms cpu=35ms rss=22.8MiB critical_miss=['retry-03']
- false exclusion: found 13/13 with the decision session as caller
- replay hybrid-v1: {"overall": {"cases_total": {"value": 33, "denominator": 33}, "cases_unavailable": {"value": 0, "denominator": 33}, "cases_error": {"value": 0, "denominator": 33}, "hit_at_k": {"value": 0.969697, "denominator": 33}, "recall_at_k": {"value": 0.969697, "denominator": 33}, "weighted_recall_at_k": {"value": 0.969697, "denominator": 33}, "all_required_at_k": {"value": 0.969697, "denominator": 33}, "precision_at_k": {"value": 0.248485, "denominator": 33}, "mrr_at_k": {"value": 0.767677, "denominator": 33}, "critical_hit_at_k": {"value": 0.941176, "denominator": 17}, "unanswerable_returned_any_rate":
- replay hybrid-evidence-v1: {"overall": {"cases_total": {"value": 33, "denominator": 33}, "cases_unavailable": {"value": 0, "denominator": 33}, "cases_error": {"value": 0, "denominator": 33}, "hit_at_k": {"value": 0.969697, "denominator": 33}, "recall_at_k": {"value": 0.969697, "denominator": 33}, "weighted_recall_at_k": {"value": 0.969697, "denominator": 33}, "all_required_at_k": {"value": 0.969697, "denominator": 33}, "precision_at_k": {"value": 0.254545, "denominator": 33}, "mrr_at_k": {"value": 0.969697, "denominator": 33}, "critical_hit_at_k": {"value": 0.941176, "denominator": 17}, "unanswerable_returned_any_rate":

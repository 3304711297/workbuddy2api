use super::*;

fn rec(ts: i64, ok: bool, out: Option<i64>, latency: i64, ttft: Option<i64>) -> UsageRecord {
    UsageRecord {
        ts,
        ok,
        input_tokens: Some(10),
        output_tokens: out,
        latency_ms: latency,
        ttft_ms: ttft,
        ..Default::default()
    }
}

/// 带模型名的样本（明细查询测试用）
fn mrec(ts: i64, model: &str, ok: bool) -> UsageRecord {
    UsageRecord {
        ts,
        ok,
        model: model.to_string(),
        input_tokens: Some(100),
        output_tokens: Some(50),
        latency_ms: 200,
        ..Default::default()
    }
}

#[test]
fn filter_by_model_is_case_insensitive_and_substring() {
    let rs = vec![
        mrec(100, "gpt-5.6-terra", true),
        mrec(200, "gpt-5.6-sol", true),
        mrec(300, "claude-sonnet-4.5", false),
    ];
    // 子串 + 大小写不敏感
    let q = UsageQuery { model: Some("TERRA".into()), ..Default::default() };
    let got = filter_usage_records(&rs, &q);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].model, "gpt-5.6-terra");

    // 空前缀/空白视为不过滤
    let q2 = UsageQuery { model: Some("   ".into()), ..Default::default() };
    assert_eq!(filter_usage_records(&rs, &q2).len(), 3);
}

#[test]
fn filter_by_status_and_since() {
    let rs = vec![
        mrec(100, "a", true),
        mrec(200, "b", false),
        mrec(300, "c", true),
    ];
    let q = UsageQuery { status: Some("failed".into()), ..Default::default() };
    let got = filter_usage_records(&rs, &q);
    assert_eq!(got.len(), 1);
    assert!(!got[0].ok);

    let q2 = UsageQuery { status: Some("ok".into()), ..Default::default() };
    assert_eq!(filter_usage_records(&rs, &q2).len(), 2);

    // since_ms 含边界（ts >= since）
    let q3 = UsageQuery { since_ms: Some(200), ..Default::default() };
    let got3 = filter_usage_records(&rs, &q3);
    assert_eq!(got3.len(), 2);
    assert_eq!(got3[0].ts, 200);

    // 组合条件
    let q4 = UsageQuery { status: Some("ok".into()), since_ms: Some(200), ..Default::default() };
    let got4 = filter_usage_records(&rs, &q4);
    assert_eq!(got4.len(), 1);
    assert_eq!(got4[0].ts, 300);

    // 未知 status 值 → 不过滤
    let q5 = UsageQuery { status: Some("weird".into()), ..Default::default() };
    assert_eq!(filter_usage_records(&rs, &q5).len(), 3);
}

#[test]
fn paginate_bounds_and_totals() {
    let rs: Vec<UsageRecord> = (0..25).map(|i| mrec(i as i64, "m", true)).collect();
    let refs: Vec<&UsageRecord> = rs.iter().collect();

    // 第一页
    let (page1, total, pages) = paginate_usage_refs(&refs, 1, 10);
    assert_eq!(total, 25);
    assert_eq!(pages, 3);
    assert_eq!(page1.len(), 10);
    assert_eq!(page1[0].ts, 0);

    // 末页不足一整页
    let (page3, _, _) = paginate_usage_refs(&refs, 3, 10);
    assert_eq!(page3.len(), 5);
    assert_eq!(page3[0].ts, 20);

    // 越界页 → 空列表但 total/pages 如实
    let (over, total2, pages2) = paginate_usage_refs(&refs, 99, 10);
    assert!(over.is_empty());
    assert_eq!(total2, 25);
    assert_eq!(pages2, 3);

    // page=0 视作 1；page_size=0 视作 1（防御脏入参）
    let (p0, _, _) = paginate_usage_refs(&refs, 0, 10);
    assert_eq!(p0.len(), 10);
    let (ps0, _, pages3) = paginate_usage_refs(&refs, 1, 0);
    assert_eq!(ps0.len(), 1);
    assert_eq!(pages3, 25);

    // 空输入
    let (empty, t0, p0c) = paginate_usage_refs(&[], 1, 10);
    assert!(empty.is_empty());
    assert_eq!(t0, 0);
    assert_eq!(p0c, 1); // 至少 1 页，避免前端除零
}

#[test]
fn group_by_model_orders_by_requests_desc() {
    let rs = vec![
        mrec(1, "alpha", true),
        mrec(2, "beta", false),
        mrec(3, "alpha", true),
        mrec(4, "alpha", false),
        mrec(5, "", true), // 空模型名归入 (未知)
    ];
    let groups = group_usage_by_model(&rs);
    assert_eq!(groups.len(), 3);
    // 降序：alpha(3) > beta(1)
    assert_eq!(groups[0]["model"], "alpha");
    assert_eq!(groups[0]["requests"], 3);
    assert_eq!(groups[0]["ok"], 2);
    assert_eq!(groups[0]["failed"], 1);
    assert_eq!(groups[0]["input_tokens"], 300);
    assert_eq!(groups[0]["output_tokens"], 150);
    assert_eq!(groups[0]["avg_latency_ms"], 200);
    assert_eq!(groups[1]["model"], "beta");
    // (未知) 与 beta 同为 1 次，排序稳定即可（只断言存在）
    let unknown = groups.iter().find(|g| g["model"] == "(未知)");
    assert!(unknown.is_some(), "空模型名应归入 (未知)");
    // 无数据 → 空数组（非 null）
    assert!(group_usage_by_model(&[]).is_empty());
}

#[test]
fn query_events_assembles_paged_response_newest_first() {
    let rs = vec![
        mrec(1, "alpha", true),
        mrec(2, "alpha", true),
        mrec(3, "alpha", true),
        mrec(4, "alpha", false),
        mrec(5, "alpha", false),
        mrec(6, "beta", true),
    ];
    // 过滤 alpha + ok：3 条（ts=1,2,3）；按最新在前 → [3,2,1]
    let q = UsageQuery {
        model: Some("alpha".into()),
        status: Some("ok".into()),
        page: Some(2),
        page_size: Some(2),
        ..Default::default()
    };
    let v = query_usage_events(&rs, &q);
    assert_eq!(v["total"], 3);
    assert_eq!(v["page"], 2);
    assert_eq!(v["page_size"], 2);
    assert_eq!(v["total_pages"], 2);
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "第 2 页应只剩 1 条");
    assert_eq!(items[0]["ts"], 1, "最新在前后，第 2 页末条应是最早的 ts=1");
    assert_eq!(items[0]["model"], "alpha");
    assert_eq!(items[0]["ok"], true);
    assert_eq!(items[0]["input_tokens"], 100);
    assert_eq!(items[0]["output_tokens"], 50);
    assert_eq!(items[0]["latency_ms"], 200);

    // 缺省入参：page=1、page_size=50（与 EasyCLIProxyAPI 的 50/页 对齐）
    let v2 = query_usage_events(&rs, &UsageQuery::default());
    assert_eq!(v2["page"], 1);
    assert_eq!(v2["page_size"], 50);
    assert_eq!(v2["total"], 6);
    let items2 = v2["items"].as_array().unwrap();
    assert_eq!(items2[0]["ts"], 6, "首条应为最新的 ts=6");

    // 空输入 → 空 items 且 total=0、total_pages=1
    let v3 = query_usage_events(&[], &UsageQuery::default());
    assert_eq!(v3["total"], 0);
    assert_eq!(v3["total_pages"], 1);
    assert!(v3["items"].as_array().unwrap().is_empty());
}

#[test]
fn query_events_includes_failure_and_fallback_fields() {
    let mut failed = mrec(10, "gpt-5.6-terra", false);
    failed.error = Some("HTTP 429 rate limited".into());
    failed.retry_count = 2;
    failed.retry_reason = Some("503".into());
    let mut downgraded = mrec(20, "gpt-5.6-sol", true);
    downgraded.requested_model = Some("gpt-5.6-terra".into());
    downgraded.actual_model = Some("gpt-5.6-sol".into());
    downgraded.fallback_reason = Some("model unavailable".into());
    let rs = vec![failed, downgraded];

    let v = query_usage_events(&rs, &UsageQuery::default());
    let items = v["items"].as_array().unwrap();
    // 最新在前 → downgraded 在前
    assert_eq!(items[0]["requested_model"], "gpt-5.6-terra");
    assert_eq!(items[0]["fallback_reason"], "model unavailable");
    assert_eq!(items[1]["error"], "HTTP 429 rate limited");
    assert_eq!(items[1]["retry_count"], 2);
}

#[test]
fn query_events_includes_model_analysis() {
    let rs = vec![
        mrec(1, "alpha", true),
        mrec(2, "alpha", true),
        mrec(3, "beta", false),
    ];
    let v = query_usage_events(&rs, &UsageQuery::default());
    let models = v["analysis"]["models"].as_array().unwrap();
    assert_eq!(models.len(), 2, "两个模型应各成一组");
    assert_eq!(models[0]["model"], "alpha");
    assert_eq!(models[0]["requests"], 2);
    assert_eq!(models[0]["ok"], 2);
    assert_eq!(models[1]["model"], "beta");
    assert_eq!(models[1]["failed"], 1);

    // 分析随过滤器同步（只看 beta → 只剩 beta 组）
    let q = UsageQuery { model: Some("beta".into()), ..Default::default() };
    let v2 = query_usage_events(&rs, &q);
    let models2 = v2["analysis"]["models"].as_array().unwrap();
    assert_eq!(models2.len(), 1);
    assert_eq!(models2[0]["model"], "beta");
}

#[test]
fn tps_buckets_and_today_split() {
    let now: i64 = 1_700_000_000_000; // 2023-11-14T22:13:20Z
    let cur_hour_bucket = now.div_euclid(3_600_000);
    let h0 = cur_hour_bucket * 3_600_000;
    let records = vec![
        rec(h0, true, Some(100), 1_000, Some(200)),               // 有效样本: dur 800ms
        rec(h0, true, Some(50), 500, None),                       // ttft 缺失 → 不计 TPS
        rec(h0, false, Some(999), 100, Some(10)),                 // 失败 → 不计 TPS
        rec(h0 - 3_600_000, true, Some(300), 2_000, Some(500)),   // 上一小时: dur 1500ms
    ];
    // local_midnight = h0 → 全部计入 today
    let v = aggregate_usage(&records, now, h0);
    let overall = &v["overall"];
    assert_eq!(overall["requests"], 4);
    assert_eq!(overall["ok"], 3);
    assert_eq!(overall["failed"], 1);
    assert_eq!(overall["tps_samples"], 2);
    // TPS = (100+300)*1000 / (800+1500) ≈ 173.91
    let tps = overall["tps"].as_f64().unwrap();
    assert!((tps - 400_000.0 / 2_300.0).abs() < 0.01, "tps={tps}");
    let avg = overall["avg_latency_ms"].as_i64().unwrap();
    assert_eq!(avg, (1_000 + 500 + 100 + 2_000) / 4);
    let hourly = v["hourly"].as_array().unwrap();
    assert_eq!(hourly.len(), 48);
    assert_eq!(hourly[47]["ts"].as_i64().unwrap(), h0);
    assert_eq!(hourly[47]["requests"], 3);
    assert_eq!(hourly[47]["output_tokens"], 100 + 50 + 999); // 失败行 tokens 仍计入总量（不进 TPS）
    assert_eq!(hourly[46]["ts"].as_i64().unwrap(), h0 - 3_600_000);
    assert_eq!(hourly[46]["output_tokens"], 300);
    assert_eq!(hourly[0]["requests"], 0); // 空桶零填充
    assert_eq!(v["today"]["requests"], 3); // 上一小时记录（ts < h0=local_midnight）不算今天

    // 桶内成功/失败/输入拆分：前端 summarizeClipped 依赖这些字段按范围裁剪统计卡
    // （缺任一个会让「成功 N · 失败 N」静默归零，历史缺陷）。
    assert_eq!(hourly[47]["ok"], 2); // 该桶 3 条记录里 2 条成功
    assert_eq!(hourly[47]["failed"], 1);
    assert_eq!(hourly[47]["input_tokens"], 10 * 3); // rec() 的 input_tokens 固定为 10/条
    assert_eq!(hourly[46]["ok"], 1);
    assert_eq!(hourly[46]["failed"], 0);
    assert_eq!(hourly[46]["input_tokens"], 10);
    assert_eq!(hourly[0]["ok"], 0); // 空桶各项零填充
    assert_eq!(hourly[0]["failed"], 0);
    assert_eq!(hourly[0]["input_tokens"], 0);

    // local_midnight 晚于该记录 → 不计 today，仍计 overall
    let v2 = aggregate_usage(&records[..1], now, h0 + 1);
    assert_eq!(v2["today"]["requests"], 0);
    assert_eq!(v2["overall"]["requests"], 1);
}

#[test]
fn tps_burst_guard_falls_back_to_end_to_end_latency() {
    let now: i64 = 1_700_000_000_000;
    let h0 = now.div_euclid(3_600_000) * 3_600_000;
    let cases = [
        // 攒批样本（TTFB 34.005s + 251ms 窗口，1554 tok -> 6191 tok/s）退回端到端 34256ms
        ("burst", 1554, 34_256, 34_005, 1554.0 * 1000.0 / 34_256.0),
        // 速率超上限（406ms 吐 347 tok -> 854.7 tok/s）退回端到端 3881ms
        ("rate_cap", 347, 3_881, 3_475, 347.0 * 1000.0 / 3_881.0),
        // TTFB/窗口比超 20（28s / 1s = 28）退回端到端 29000ms
        ("ratio_cap", 45, 29_000, 28_000, 45.0 * 1000.0 / 29_000.0),
        // 短窗口 < 200ms 退回端到端 1050ms
        ("sub_min_window", 100, 1_050, 1_000, 100.0 * 1000.0 / 1_050.0),
        // 正常短回答（比值 12.9 <= 20，速率 26.9 <= 600）保留生成窗口 372ms
        ("valid_short", 10, 5_172, 4_800, 10.0 * 1000.0 / 372.0),
        // 负 TTFB 不得放大生成窗口，退回端到端 1000ms
        ("negative_ttft", 100, 1_000, -50, 100.0),
    ];
    for (name, out, lat, ttft, want) in cases {
        let v = aggregate_usage(&[rec(h0, true, Some(out), lat, Some(ttft))], now, h0);
        assert_eq!(v["overall"]["tps_samples"], 1, "{name}: should keep sample");
        let got = v["overall"]["tps"].as_f64().unwrap();
        assert!((got - want).abs() < 0.05, "{name}: got={got}, want={want}");
    }
    // 端到端时长 <= 0 时不计入样本，防止除零或负分母
    let zero = aggregate_usage(&[rec(h0, true, Some(10), 0, Some(-10))], now, h0);
    assert_eq!(zero["overall"]["tps_samples"], 0);
    assert_eq!(zero["overall"]["tps"].as_f64().unwrap(), 0.0);
}

#[test]
fn usage_records_cache_hits_when_file_unchanged_and_invalidates_on_change() {
    let dir = std::env::temp_dir().join(format!("wb2a_usage_cache_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("usage.jsonl");
    std::fs::write(
        &path,
        "{\"ts\":100,\"model\":\"glm-5.3\",\"ok\":true}\n{\"ts\":200,\"model\":\"glm-5.3\",\"ok\":false}\n",
    )
    .unwrap();

    let cache = std::sync::Mutex::new(UsageRecordsCache::default());
    let first = load_usage_records_cached(&cache, &path);
    assert_eq!(first.len(), 2);
    assert_eq!(cache.lock().unwrap().parse_count, 1);

    let second = load_usage_records_cached(&cache, &path);
    assert_eq!(second.len(), 2);
    assert_eq!(
        cache.lock().unwrap().parse_count,
        1,
        "文件 mtime 与长度未变时必须命中内存缓存，不得重复反序列化"
    );

    std::fs::write(
        &path,
        "{\"ts\":100,\"model\":\"glm-5.3\",\"ok\":true}\n{\"ts\":200,\"model\":\"glm-5.3\",\"ok\":false}\n{\"ts\":300,\"model\":\"glm-5.4\",\"ok\":true}\n",
    )
    .unwrap();
    let third = load_usage_records_cached(&cache, &path);
    assert_eq!(third.len(), 3);
    assert_eq!(cache.lock().unwrap().parse_count, 2);

    std::fs::remove_file(&path).unwrap();
    let fourth = load_usage_records_cached(&cache, &path);
    assert!(fourth.is_empty(), "文件删除后缓存必须失效并返回空");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn aggregate_usage_tracks_missing_tokens_and_latency_percentiles() {
    let recs = vec![
        UsageRecord { ts: 1000, ok: true, input_tokens: None, output_tokens: Some(0), latency_ms: 100, ..Default::default() },
        UsageRecord { ts: 2000, ok: true, input_tokens: Some(0), output_tokens: None, latency_ms: 200, ..Default::default() },
        UsageRecord { ts: 3000, ok: true, input_tokens: Some(10), output_tokens: Some(20), latency_ms: 300, ..Default::default() },
        UsageRecord { ts: 4000, ok: true, input_tokens: Some(10), output_tokens: Some(20), latency_ms: 400, ..Default::default() },
    ];
    let s4 = aggregate_usage(&recs, 5000, 1500);
    assert_eq!(s4["overall"]["input_missing"], 1);
    assert_eq!(s4["overall"]["output_missing"], 1);
    assert_eq!(s4["today"]["input_missing"], 0);
    assert_eq!(s4["today"]["output_missing"], 1);
    assert!(s4["overall"]["p50_latency_ms"].is_null(), "<5 samples must omit p50");
    assert!(s4["overall"]["p95_latency_ms"].is_null(), "<5 samples must omit p95");

    let mut recs5 = recs;
    recs5.push(UsageRecord { ts: 5000, ok: true, input_tokens: Some(5), output_tokens: Some(5), latency_ms: 500, ..Default::default() });
    let s5 = aggregate_usage(&recs5, 6000, 1500);
    assert_eq!(s5["overall"]["p50_latency_ms"], 300);
    assert_eq!(s5["overall"]["p95_latency_ms"], 500);
}

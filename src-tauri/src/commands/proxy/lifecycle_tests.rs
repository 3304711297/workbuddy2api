pub(super) use super::*;

mod lifecycle_tests {
    use super::*;
    use crate::commands::proxy::orphan::tests::test_helpers::{
        spawn_test_exit_child, spawn_test_sleep_child,
    };

    #[test]
    fn windows_only_sidecar_and_kill_paths_contain_no_linux_or_macos_branches() {
        let src = concat!(include_str!("lifecycle.rs"), "\n", include_str!("orphan.rs"));
        let production = src.split("#[cfg(test)]").next().unwrap_or(src);
        assert!(!production.contains("unknown-linux-gnu"));
        assert!(!production.contains("apple-darwin"));
        assert!(!production.contains("unix_kill_tree_cmd"));
        assert!(!production.contains("cmd.process_group(0)"));
        assert!(production.contains("workbuddy2api-core-x86_64-pc-windows-msvc.exe"));
    }

    #[test]
    fn test_stop_for_exit_without_child_is_immediate() {
        // 句柄为空 = 本 GUI 从未启动过内核。退出路径必须立刻返回：一旦这里退化成
        // 孤儿探测（起 PowerShell 查端口），耗时就是 1.7s 起的秒级开销。
        let handle = crate::ProxyHandle(std::sync::Mutex::new(None));
        let start = std::time::Instant::now();
        stop_for_exit(&handle);
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(200),
            "空句柄的退出路径不应阻塞，实测 {elapsed:?}"
        );
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn test_stop_for_exit_reaps_already_exited_child() {
        let mut child = spawn_test_exit_child();
        assert!(wait_timeout(
            &mut child,
            std::time::Duration::from_millis(3000)
        ));
        let handle = crate::ProxyHandle(std::sync::Mutex::new(Some(crate::ProxyChild {
            child,
            port: 8787,
        })));
        stop_for_exit(&handle);
        assert!(
            handle.0.lock().unwrap().is_none(),
            "已自行退出的子进程应被回收句柄"
        );
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn test_stop_for_exit_kills_running_child_without_blocking() {
        let child = spawn_test_sleep_child(30, true);
        let pid = child.id();
        let handle = crate::ProxyHandle(std::sync::Mutex::new(Some(crate::ProxyChild {
            child,
            port: 8787,
        })));

        let start = std::time::Instant::now();
        stop_for_exit(&handle);
        let elapsed = start.elapsed();
        // 关键断言：退出路径只负责「把 taskkill 拉起来」，不等它跑完
        assert!(
            elapsed < std::time::Duration::from_millis(300),
            "退出路径不应等待 taskkill，实测 {elapsed:?}"
        );

        // taskkill 异步生效：轮询确认子进程确实被带走（证明 fire-and-forget 真的杀到了）
        let mut waited = 0u64;
        loop {
            std::thread::sleep(std::time::Duration::from_millis(50));
            waited += 50;
            let mut guard = handle.0.lock().unwrap();
            if let Some(entry) = guard.as_mut() {
                if matches!(entry.child.try_wait(), Ok(Some(_))) {
                    break;
                }
            }
            if waited > 5000 {
                panic!("taskkill 未在 5s 内结束子进程 (PID {pid})");
            }
        }
    }

    #[test]
    fn test_proxy_stop_lifecycle_state_consistency() {
        // 验证 Child/PID 状态自洽：
        // 1. 已提前退出的进程能被检测到退出并安全 take 释放句柄
        let mut child = spawn_test_exit_child();
        let _ = child.wait(); // 确保已经退出

        let handle = ProxyHandle(std::sync::Mutex::new(Some(crate::ProxyChild {
            child,
            port: 8787,
        })));
        {
            let mut guard = handle.0.lock().unwrap();
            let entry = guard.as_mut().unwrap();
            assert!(entry.child.try_wait().unwrap().is_some());
            // 确认已退出后 take 释放
            let _ = guard.take();
        }

        // 2. 重复执行：再次检查时 guard 为 None，完全安全幂等
        {
            let guard = handle.0.lock().unwrap();
            assert!(guard.is_none(), "释放后应为 None，重复 stop 不发生 panic");
        }
    }

    #[test]
    fn test_active_child_port_or_reap_returns_actual_port_and_reaps_exited() {
        let child = spawn_test_sleep_child(10, false);
        let handle = crate::ProxyHandle(std::sync::Mutex::new(Some(crate::ProxyChild {
            child,
            port: 8787,
        })));
        {
            let mut guard = handle.0.lock().unwrap();
            // 无论外层传入期望端口是什么，必须返回子进程实际启动时的端口 8787
            assert_eq!(active_child_port_or_reap(&mut guard).unwrap(), Some(8787));
            let entry = guard.as_mut().unwrap();
            let _ = entry.child.kill();
            let _ = entry.child.wait();
            // 进程已退出时必须回收句柄并返回 None
            assert_eq!(active_child_port_or_reap(&mut guard).unwrap(), None);
            assert!(guard.is_none());
        }
    }

    #[test]
    fn test_orphan_candidate_ports_dedups_and_orders_explicit_before_cfg() {
        assert_eq!(
            dedup_candidate_ports(&[Some(8787), Some(9123)]),
            vec![8787, 9123]
        );
        assert_eq!(
            dedup_candidate_ports(&[Some(8787), Some(8787)]),
            vec![8787]
        );
        assert_eq!(dedup_candidate_ports(&[None, Some(9123)]), vec![9123]);
        assert_eq!(
            dedup_candidate_ports(&[Some(0), Some(8787), Some(9123), Some(8787)]),
            vec![8787, 9123]
        );
    }

    #[test]
    fn test_runtime_port_hint_roundtrip_and_clear() {
        let dir = std::env::temp_dir().join(format!("wb2api_port_hint_test_{}", std::process::id()));
        let hint_file = dir.join("proxy.port");
        clear_runtime_port_hint_at(&hint_file);
        assert_eq!(read_runtime_port_hint_from(&hint_file), None);

        write_runtime_port_hint_to(&hint_file, 8787);
        assert_eq!(read_runtime_port_hint_from(&hint_file), Some(8787));

        clear_runtime_port_hint_at(&hint_file);
        assert_eq!(read_runtime_port_hint_from(&hint_file), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_reap_exited_child_collects_dead_entry_port_and_hint_for_orphan_scan() {
        let mut child = spawn_test_exit_child();
        let _ = child.wait();

        let handle = crate::ProxyHandle(std::sync::Mutex::new(Some(crate::ProxyChild {
            child,
            port: 8787,
        })));
        let mut guard = handle.0.lock().unwrap();
        let (had_exited, candidates) =
            reap_exited_child_and_collect_ports(&mut guard, None, Some(8799), 9123).unwrap();
        assert!(had_exited, "已退出的直接子进程应触发回收标记");
        assert!(guard.is_none(), "退出句柄应被取走释放");
        assert_eq!(
            candidates,
            vec![8787, 8799, 9123],
            "即使 direct child 提前退出，仍必须对原端口 8787 与配置端口保留孤儿扫尾清单"
        );
    }

    #[test]
    fn test_validate_health_response_rejects_non_2xx_and_foreign_json() {
        assert!(validate_health_response(404, r#"{"detail":"Not Found"}"#).is_err());
        assert!(validate_health_response(200, r#"{"detail":"Not Found"}"#).is_err());
        assert!(validate_health_response(200, r#"{"status":"starting"}"#).is_err());
        assert!(validate_health_response(503, r#"{"status":"ok"}"#).is_err());
        let ok = validate_health_response(200, r#"{"status":"ok","authenticated":true}"#).unwrap();
        assert_eq!(ok["status"], "ok");
    }

    #[test]
    fn test_start_failure_message_includes_reason_and_log_tail() {
        let lines: Vec<String> = (1..=30).map(|i| format!("line-{i}")).collect();
        let tail = lines.join("\n");
        let msg = start_failure_message("内核进程已退出", Some(&tail));
        assert!(msg.contains("内核进程已退出"));
        assert!(msg.contains("line-30"), "应保留日志尾部最后一行");
        assert!(!msg.contains("line-1\n"), "超长日志只保留最后 20 行");
        let no_tail = start_failure_message("超时", None);
        assert!(no_tail.contains("超时"));
        assert!(no_tail.contains("proxy_stdout.log"));
    }

    #[test]
    fn test_kernel_identity_reports_compile_time_fields() {
        let id = proxy_kernel_identity();
        assert_eq!(id["kernel"], "workbuddy2api-core");
        assert!(!id["version"].as_str().unwrap_or("").is_empty());
        assert!(!id["build_sha"].as_str().unwrap_or("").is_empty());
    }
}

mod sidecar_resolver_tests {
    use super::*;

    /// 建一个本用例独占的临时目录（不碰真实用户目录，避免并行用例互相踩）。
    fn unique_temp_dir(tag: &str) -> PathBuf {
        let unique = format!(
            "wb2a_sidecar_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"fake-sidecar").unwrap();
    }

    #[test]
    fn pick_sidecar_binary_follows_exe_dir_then_resource_then_repo_binaries() {
        let root = unique_temp_dir("sidecar_pick");
        let exe_dir = root.join("app").join("bin");
        let exe_path = exe_dir.join("workbuddy2api.exe");
        let res_dir = root.join("res");
        let (plain_name, triple_name) = sidecar_binary_names();

        // 3. Fallback to ancestor src-tauri/binaries/<triple>
        let repo_bin = root
            .join("app")
            .join("src-tauri")
            .join("binaries")
            .join(triple_name);
        touch(&repo_bin);
        assert_eq!(
            pick_sidecar_binary(Some(&exe_path), Some(&res_dir), None),
            Some(repo_bin.clone())
        );

        // 2. resource_dir overrides ancestor fallback
        let res_bin = res_dir.join(plain_name);
        touch(&res_bin);
        assert_eq!(
            pick_sidecar_binary(Some(&exe_path), Some(&res_dir), None),
            Some(res_bin.clone())
        );

        // 1. exe sibling overrides everything
        let exe_bin = exe_dir.join(plain_name);
        touch(&exe_bin);
        assert_eq!(
            pick_sidecar_binary(Some(&exe_path), Some(&res_dir), None),
            Some(exe_bin)
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}

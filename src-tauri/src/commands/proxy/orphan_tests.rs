pub(super) use super::*;

pub(in crate::commands::proxy) mod test_helpers {
    use std::process::{Command, Stdio};

    pub(in crate::commands::proxy) fn spawn_test_sleep_child(seconds: u32, hide_window: bool) -> std::process::Child {
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let mut cmd = Command::new("ping");
            cmd.args(["-n", &(seconds + 1).to_string(), "127.0.0.1"])
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if hide_window {
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            cmd.spawn().expect("failed to spawn test sleep process")
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (seconds, hide_window);
            panic!("仅支持 Windows 平台测试")
        }
    }

    pub(in crate::commands::proxy) fn spawn_test_exit_child() -> std::process::Child {
        #[cfg(target_os = "windows")]
        {
            Command::new("cmd")
                .args(["/C", "exit", "0"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("failed to spawn test exit process")
        }
        #[cfg(not(target_os = "windows"))]
        panic!("仅支持 Windows 平台测试")
    }
}

mod process_kill_tests {
    use super::*;
    use super::test_helpers::{spawn_test_sleep_child};
    use std::collections::HashMap;

    #[test]
    fn test_kill_process_tree_by_pid_nonexistent() {
        // 传入不存在的 PID：应明确返回 Err 且不 panic
        let res = kill_process_tree_by_pid(9_999_999);
        assert!(res.is_err(), "不存在的 PID 应返回 Err");
        assert!(kill_process_tree_by_pid(0).is_err(), "PID 0 应拒绝并返回 Err");
    }

    #[test]
    fn test_kill_process_tree_by_pid_real_process() {
        // 启动一个休眠 10 秒的独立子进程
        let mut child = spawn_test_sleep_child(10, false);
        let pid = child.id();
        assert!(pid > 0);

        // 使用精确 PID 结束进程树，taskkill 成功
        assert!(kill_process_tree_by_pid(pid).is_ok());

        // 有界等待确认退出
        assert!(wait_timeout(&mut child, std::time::Duration::from_millis(600)));
    }

    #[test]
    fn test_wait_timeout_does_not_block_forever() {
        // 验证即使子进程未退出，wait_timeout 也会在限定时间内返回 false，绝不无限挂起
        let mut child = spawn_test_sleep_child(5, false);

        let start = std::time::Instant::now();
        let exited = wait_timeout(&mut child, std::time::Duration::from_millis(60));
        let elapsed = start.elapsed();

        assert!(!exited, "5s 进程在 60ms 内不应被标记为退出");
        assert!(elapsed < std::time::Duration::from_millis(300), "不得发生无限阻塞");

        // 清理测试子进程
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn orphan_climber_tracks_rust_sidecar_and_ignores_gui_exe() {
        use super::orphan_killer::{climb_to_orphan_root_with, ProcessLookup};
        use std::collections::HashMap;

        assert!(!is_proxy_kernel_cmdline("C:\\app\\workbuddy2api.exe --port 8787"));
        assert!(is_proxy_kernel_cmdline("C:\\app\\workbuddy2api-core.exe --port 8787"));

        let mut table = HashMap::new();
        table.insert(
            7001,
            ProcessLookup::Alive {
                cmdline: "C:\\app\\workbuddy2api-core.exe --port 8787".into(),
                parent_pid: Some(7000),
            },
        );
        table.insert(
            7000,
            ProcessLookup::Alive {
                cmdline: "C:\\app\\workbuddy2api.exe".into(),
                parent_pid: Some(1),
            },
        );
        let lookup = |pid: u32| Ok(table.get(&pid).cloned().unwrap_or(ProcessLookup::NotFound));
        assert_eq!(climb_to_orphan_root_with(7001, lookup).unwrap(), None);

        table.insert(7000, ProcessLookup::NotFound);
        let lookup = |pid: u32| Ok(table.get(&pid).cloned().unwrap_or(ProcessLookup::NotFound));
        assert_eq!(climb_to_orphan_root_with(7001, lookup).unwrap(), Some(7001));
    }

    #[test]
    fn legacy_python_backend_cmdline_detection() {
        assert!(is_legacy_python_backend_cmdline(
            r#""C:\Users\x\AppData\Local\workbuddy2api\runtime\python.exe" converter.py --port 8787"#
        ));
        assert!(is_legacy_python_backend_cmdline(
            r"C:\Python311\python.exe -u converter.py --desensitize"
        ));
        assert!(is_legacy_python_backend_cmdline(
            r"C:\Python311\pythonw.exe converter.py"
        ));
        assert!(!is_legacy_python_backend_cmdline(
            "C:\\app\\workbuddy2api-core.exe --port 8787"
        ));
        assert!(!is_legacy_python_backend_cmdline("notepad.exe converter.py"));
        assert!(!is_legacy_python_backend_cmdline("C:\\Python311\\python.exe main.py"));
    }

    #[test]
    fn classify_listener_with_supports_kernel_legacy_and_other_owners() {
        use super::orphan_killer::{classify_listener_with, PortOccupant, ProcessLookup};

        // 孤儿内核：父进程已死
        let mut table = HashMap::new();
        table.insert(
            100,
            ProcessLookup::Alive {
                cmdline: "C:\\app\\workbuddy2api-core.exe --port 8787".into(),
                parent_pid: Some(50),
            },
        );
        table.insert(50, ProcessLookup::NotFound);
        let lookup = |pid: u32| Ok(table.get(&pid).cloned().unwrap_or(ProcessLookup::NotFound));
        assert_eq!(
            classify_listener_with(100, lookup).unwrap(),
            PortOccupant::KernelOrphan { pid: 100 }
        );

        // 仍被存活 GUI 管理的内核：不杀，归类为占用
        let mut table = HashMap::new();
        table.insert(
            101,
            ProcessLookup::Alive {
                cmdline: "C:\\app\\workbuddy2api-core.exe --port 8787".into(),
                parent_pid: Some(60),
            },
        );
        table.insert(
            60,
            ProcessLookup::Alive {
                cmdline: "C:\\app\\workbuddy2api.exe".into(),
                parent_pid: None,
            },
        );
        let lookup = |pid: u32| Ok(table.get(&pid).cloned().unwrap_or(ProcessLookup::NotFound));
        assert_eq!(
            classify_listener_with(101, lookup).unwrap(),
            PortOccupant::KernelManaged {
                pid: 101,
                label: "C:\\app\\workbuddy2api-core.exe".into(),
            }
        );

        // 旧版 Python 后端
        let mut table = HashMap::new();
        table.insert(
            102,
            ProcessLookup::Alive {
                cmdline: r#""C:\app\runtime\python.exe" converter.py --port 8787"#.into(),
                parent_pid: Some(70),
            },
        );
        table.insert(70, ProcessLookup::NotFound);
        let lookup = |pid: u32| Ok(table.get(&pid).cloned().unwrap_or(ProcessLookup::NotFound));
        assert_eq!(
            classify_listener_with(102, lookup).unwrap(),
            PortOccupant::LegacyPython { pid: 102 }
        );

        // 无关进程（nginx）：绝不误杀
        let mut table = HashMap::new();
        table.insert(
            103,
            ProcessLookup::Alive {
                cmdline: "C:\\nginx\\nginx.exe -g daemon off;".into(),
                parent_pid: Some(1),
            },
        );
        let lookup = |pid: u32| Ok(table.get(&pid).cloned().unwrap_or(ProcessLookup::NotFound));
        assert_eq!(
            classify_listener_with(103, lookup).unwrap(),
            PortOccupant::Other {
                pid: 103,
                label: "C:\\nginx\\nginx.exe".into(),
            }
        );

        // 监听者瞬间消失 → 视为空闲
        assert_eq!(
            classify_listener_with(999, |_| Ok(ProcessLookup::NotFound)).unwrap(),
            PortOccupant::Free
        );
    }
}

mod orphan_climb_tests {
    use super::orphan_killer::{climb_to_orphan_root_with, ProcessLookup};
    use std::collections::HashMap;

    #[test]
    fn test_climb_real_world_chain_4344_9180_9284_dead() {
        // 4344(workbuddy2api-core) -> 9180(workbuddy2api-core) -> 9284(dead)
        // 预期返回孤儿根 9180（9180 是边车内核且父已死）
        let mut map = HashMap::new();
        map.insert(4344, ProcessLookup::Alive {
            cmdline: "C:\\app\\workbuddy2api-core.exe --usage-log".into(),
            parent_pid: Some(9180),
        });
        map.insert(9180, ProcessLookup::Alive {
            cmdline: "C:\\app\\workbuddy2api-core.exe --desensitize".into(),
            parent_pid: Some(9284),
        });
        map.insert(9284, ProcessLookup::NotFound);

        let res = climb_to_orphan_root_with(4344, |pid| {
            Ok(map.get(&pid).cloned().unwrap_or(ProcessLookup::NotFound))
        });
        assert_eq!(res, Ok(Some(9180)));
    }

    #[test]
    fn test_climb_chain_with_alive_gui_is_not_orphan() {
        // 4344(workbuddy2api-core) -> 9180(workbuddy2api-core) -> 9284(活 GUI workbuddy2api.exe)
        // 链路顶端有活着的 GUI 管理，不是孤儿，不杀
        let mut map = HashMap::new();
        map.insert(4344, ProcessLookup::Alive {
            cmdline: "C:\\app\\workbuddy2api-core.exe".into(),
            parent_pid: Some(9180),
        });
        map.insert(9180, ProcessLookup::Alive {
            cmdline: "C:\\app\\workbuddy2api-core.exe".into(),
            parent_pid: Some(9284),
        });
        map.insert(9284, ProcessLookup::Alive {
            cmdline: "workbuddy2api.exe".into(),
            parent_pid: None,
        });

        let res = climb_to_orphan_root_with(4344, |pid| {
            Ok(map.get(&pid).cloned().unwrap_or(ProcessLookup::NotFound))
        });
        assert_eq!(res, Ok(None));
    }

    #[test]
    fn test_climb_fails_closed_when_listener_query_fails() {
        // 4344 查询抛出系统级错误（WMI 挂/PS 异常）：严格 Fail-Closed 返回 Err，绝不得杀 PID
        let res = climb_to_orphan_root_with(4344, |_| {
            Err("WMI RPC server unavailable".into())
        });
        assert!(res.is_err(), "监听进程查询失败必须返回 Err");
        let err = res.unwrap_err();
        assert!(err.contains("防误杀已中止孤儿清理"));
    }

    #[test]
    fn test_climb_fails_closed_when_parent_query_fails() {
        // 4344 正常，但其父进程 9180 查询报错：严格 Fail-Closed 返回 Err，绝不盲目当成孤儿根杀掉
        let res = climb_to_orphan_root_with(4344, |pid| {
            if pid == 4344 {
                Ok(ProcessLookup::Alive {
                    cmdline: "C:\\app\\workbuddy2api-core.exe".into(),
                    parent_pid: Some(9180),
                })
            } else {
                Err("Access Denied".into())
            }
        });
        assert!(res.is_err(), "祖先查询失败必须 Fail-Closed 返回 Err");
        let err = res.unwrap_err();
        assert!(err.contains("防误杀已中止孤儿清理"));
    }

    #[test]
    fn test_climb_returns_none_for_non_converter_process() {
        // 8787 端口被 nginx.exe 占用：不是反代内核，直接放行不杀
        let res = climb_to_orphan_root_with(5000, |_| {
            Ok(ProcessLookup::Alive {
                cmdline: "nginx.exe -g daemon off;".into(),
                parent_pid: Some(1),
            })
        });
        assert_eq!(res, Ok(None));
    }

    #[test]
    fn test_climb_returns_none_when_start_pid_already_dead() {
        // 监听者瞬间已退出
        let res = climb_to_orphan_root_with(4344, |_| Ok(ProcessLookup::NotFound));
        assert_eq!(res, Ok(None));
    }

    #[test]
    fn test_climb_single_level_orphan() {
        // 9180(workbuddy2api-core) -> 9284(dead)
        let res = climb_to_orphan_root_with(9180, |pid| {
            if pid == 9180 {
                Ok(ProcessLookup::Alive {
                    cmdline: "C:\\app\\workbuddy2api-core.exe".into(),
                    parent_pid: Some(9284),
                })
            } else {
                Ok(ProcessLookup::NotFound)
            }
        });
        assert_eq!(res, Ok(Some(9180)));
    }

    #[test]
    fn test_climb_cycle_defense() {
        // A -> B -> A 环路：步数上限防环退出，返回 None
        let res = climb_to_orphan_root_with(100, |pid| {
            if pid == 100 {
                Ok(ProcessLookup::Alive {
                    cmdline: "workbuddy2api-core".into(),
                    parent_pid: Some(200),
                })
            } else {
                Ok(ProcessLookup::Alive {
                    cmdline: "workbuddy2api-core".into(),
                    parent_pid: Some(100),
                })
            }
        });
        assert_eq!(res, Ok(None));
    }
}

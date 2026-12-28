pub(super) use super::*;

pub(in crate::commands::proxy) mod test_helpers {
    use std::process::{Command, Stdio};

    pub(in crate::commands::proxy) fn spawn_test_sleep_child(seconds: u32, hide_window: bool) -> std::process::Child {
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

    pub(in crate::commands::proxy) fn spawn_test_exit_child() -> std::process::Child {
        Command::new("cmd")
            .args(["/C", "exit", "0"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn test exit process")
    }
}

fn alive(cmdline: &str, parent_pid: Option<u32>) -> orphan_killer::ProcessLookup {
    orphan_killer::ProcessLookup::Alive {
        cmdline: cmdline.into(),
        argv: split_simple_cmdline(cmdline),
        parent_pid,
    }
}

mod process_kill_tests {
    use super::*;
    use super::test_helpers::spawn_test_sleep_child;
    use std::collections::HashMap;

    #[test]
    fn test_kill_process_tree_by_pid_nonexistent() {
        let res = kill_process_tree_by_pid(9_999_999);
        assert!(res.is_err(), "不存在的 PID 应返回 Err");
        assert!(kill_process_tree_by_pid(0).is_err(), "PID 0 应拒绝并返回 Err");
    }

    #[test]
    fn test_kill_process_tree_by_pid_real_process() {
        let mut child = spawn_test_sleep_child(10, false);
        let pid = child.id();
        assert!(pid > 0);
        assert!(kill_process_tree_by_pid(pid).is_ok());
        assert!(wait_timeout(&mut child, std::time::Duration::from_millis(600)));
    }

    #[test]
    fn test_wait_timeout_does_not_block_forever() {
        let mut child = spawn_test_sleep_child(5, false);
        let start = std::time::Instant::now();
        let exited = wait_timeout(&mut child, std::time::Duration::from_millis(60));
        let elapsed = start.elapsed();

        assert!(!exited, "5s 进程在 60ms 内不应被标记为退出");
        assert!(elapsed < std::time::Duration::from_millis(300), "不得发生无限阻塞");

        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn orphan_climber_tracks_rust_sidecar_and_ignores_gui_exe() {
        use super::orphan_killer::{climb_to_orphan_root_with, ProcessLookup};

        assert!(!is_proxy_kernel_cmdline("C:\\app\\workbuddy2api.exe --port 8787"));
        assert!(is_proxy_kernel_cmdline("C:\\app\\workbuddy2api-core.exe --port 8787"));

        let mut table = HashMap::new();
        table.insert(7001, alive("C:\\app\\workbuddy2api-core.exe --port 8787", Some(7000)));
        table.insert(7000, alive("C:\\app\\workbuddy2api.exe", Some(1)));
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
            r#""C:\Program Files\Python311\python.exe" -u "D:\workbuddy2api\converter.py" --desensitize"#
        ));
        assert!(is_legacy_python_backend_cmdline(
            r#""C:\Users\x\codebuddy2openai\venv\pythonw.exe" converter.py"#
        ));
        assert!(!is_legacy_python_backend_cmdline(
            "C:\\app\\workbuddy2api-core.exe --port 8787"
        ));
        assert!(!is_legacy_python_backend_cmdline("notepad.exe converter.py"));
        assert!(!is_legacy_python_backend_cmdline("C:\\Python311\\python.exe main.py"));
        // 严格防误杀：其它项目的 converter.py、pytest、-c、python_tool.exe 均不得匹配
        assert!(!is_legacy_python_backend_cmdline(
            r#"C:\Python311\python.exe D:\other-project\converter.py --port 8787"#
        ));
        assert!(!is_legacy_python_backend_cmdline(
            r#"C:\Python311\python.exe -m pytest test_converter.py"#
        ));
        assert!(!is_legacy_python_backend_cmdline(
            r#"C:\Python311\python.exe -c "import workbuddy2api; print('converter.py')""#
        ));
        assert!(!is_legacy_python_backend_cmdline(
            r#"C:\app\workbuddy2api\python_tool.exe converter.py"#
        ));
    }

    #[test]
    fn classify_listener_with_supports_kernel_legacy_and_other_owners() {
        use super::orphan_killer::{classify_listener_with, PortOccupant, ProcessLookup};

        // 孤儿内核：父进程已死
        let mut table = HashMap::new();
        table.insert(100, alive("C:\\app\\workbuddy2api-core.exe --port 8787", Some(50)));
        table.insert(50, ProcessLookup::NotFound);
        let lookup = |pid: u32| Ok(table.get(&pid).cloned().unwrap_or(ProcessLookup::NotFound));
        assert_eq!(
            classify_listener_with(100, lookup).unwrap(),
            PortOccupant::KernelOrphan { pid: 100 }
        );

        // 仍被存活 GUI 管理的内核：不杀，归类为占用（含空格路径不截断）
        let mut table = HashMap::new();
        table.insert(
            101,
            ProcessLookup::Alive {
                cmdline: "C:\\Program Files\\WorkBuddy2API\\workbuddy2api-core.exe --port 8787".into(),
                argv: vec![
                    "C:\\Program Files\\WorkBuddy2API\\workbuddy2api-core.exe".into(),
                    "--port".into(),
                    "8787".into(),
                ],
                parent_pid: Some(60),
            },
        );
        table.insert(60, alive("C:\\Program Files\\WorkBuddy2API\\workbuddy2api.exe", None));
        let lookup = |pid: u32| Ok(table.get(&pid).cloned().unwrap_or(ProcessLookup::NotFound));
        assert_eq!(
            classify_listener_with(101, lookup).unwrap(),
            PortOccupant::KernelManaged {
                pid: 101,
                label: "C:\\Program Files\\WorkBuddy2API\\workbuddy2api-core.exe".into(),
            }
        );

        // 旧版 Python 后端（本项目路径）
        let mut table = HashMap::new();
        table.insert(
            102,
            alive(r#""C:\app\workbuddy2api\runtime\python.exe" converter.py --port 8787"#, Some(70)),
        );
        table.insert(70, ProcessLookup::NotFound);
        let lookup = |pid: u32| Ok(table.get(&pid).cloned().unwrap_or(ProcessLookup::NotFound));
        assert_eq!(
            classify_listener_with(102, lookup).unwrap(),
            PortOccupant::LegacyPython { pid: 102 }
        );

        // 其它项目的 converter.py：不得误杀，归类为 Other
        let mut table = HashMap::new();
        table.insert(
            104,
            alive(r#"C:\Python311\python.exe D:\other\converter.py --port 8787"#, Some(1)),
        );
        let lookup = |pid: u32| Ok(table.get(&pid).cloned().unwrap_or(ProcessLookup::NotFound));
        assert_eq!(
            classify_listener_with(104, lookup).unwrap(),
            PortOccupant::Other {
                pid: 104,
                label: r"C:\Python311\python.exe".into(),
            }
        );

        // 无关进程（nginx）：绝不误杀
        let mut table = HashMap::new();
        table.insert(103, alive("C:\\nginx\\nginx.exe -g daemon off;", Some(1)));
        let lookup = |pid: u32| Ok(table.get(&pid).cloned().unwrap_or(ProcessLookup::NotFound));
        assert_eq!(
            classify_listener_with(103, lookup).unwrap(),
            PortOccupant::Other {
                pid: 103,
                label: "C:\\nginx\\nginx.exe".into(),
            }
        );

        assert_eq!(
            classify_listener_with(999, |_| Ok(ProcessLookup::NotFound)).unwrap(),
            PortOccupant::Free
        );
    }
}

mod orphan_climb_tests {
    use super::alive;
    use super::orphan_killer::{climb_to_orphan_root_with, ProcessLookup};
    use std::collections::HashMap;

    #[test]
    fn test_climb_real_world_chain_4344_9180_9284_dead() {
        let mut map = HashMap::new();
        map.insert(4344, alive("C:\\app\\workbuddy2api-core.exe --usage-log", Some(9180)));
        map.insert(9180, alive("C:\\app\\workbuddy2api-core.exe --desensitize", Some(9284)));
        map.insert(9284, ProcessLookup::NotFound);

        let res = climb_to_orphan_root_with(4344, |pid| {
            Ok(map.get(&pid).cloned().unwrap_or(ProcessLookup::NotFound))
        });
        assert_eq!(res, Ok(Some(9180)));
    }

    #[test]
    fn test_climb_chain_with_alive_gui_is_not_orphan() {
        let mut map = HashMap::new();
        map.insert(4344, alive("C:\\app\\workbuddy2api-core.exe", Some(9180)));
        map.insert(9180, alive("C:\\app\\workbuddy2api-core.exe", Some(9284)));
        map.insert(9284, alive("workbuddy2api.exe", None));

        let res = climb_to_orphan_root_with(4344, |pid| {
            Ok(map.get(&pid).cloned().unwrap_or(ProcessLookup::NotFound))
        });
        assert_eq!(res, Ok(None));
    }

    #[test]
    fn test_climb_fails_closed_when_listener_query_fails() {
        let res = climb_to_orphan_root_with(4344, |_| {
            Err("WMI RPC server unavailable".into())
        });
        assert!(res.is_err(), "监听进程查询失败必须返回 Err");
        assert!(res.unwrap_err().contains("防误杀已中止孤儿清理"));
    }

    #[test]
    fn test_climb_fails_closed_when_parent_query_fails() {
        let res = climb_to_orphan_root_with(4344, |pid| {
            if pid == 4344 {
                Ok(alive("C:\\app\\workbuddy2api-core.exe", Some(9180)))
            } else {
                Err("Access Denied".into())
            }
        });
        assert!(res.is_err(), "祖先查询失败必须 Fail-Closed 返回 Err");
        assert!(res.unwrap_err().contains("防误杀已中止孤儿清理"));
    }

    #[test]
    fn test_climb_returns_none_for_non_converter_process() {
        let res = climb_to_orphan_root_with(5000, |_| {
            Ok(alive("nginx.exe -g daemon off;", Some(1)))
        });
        assert_eq!(res, Ok(None));
    }

    #[test]
    fn test_climb_returns_none_when_start_pid_already_dead() {
        let res = climb_to_orphan_root_with(4344, |_| Ok(ProcessLookup::NotFound));
        assert_eq!(res, Ok(None));
    }

    #[test]
    fn test_climb_single_level_orphan() {
        let res = climb_to_orphan_root_with(9180, |pid| {
            if pid == 9180 {
                Ok(alive("C:\\app\\workbuddy2api-core.exe", Some(9284)))
            } else {
                Ok(ProcessLookup::NotFound)
            }
        });
        assert_eq!(res, Ok(Some(9180)));
    }

    #[test]
    fn test_climb_cycle_defense() {
        let res = climb_to_orphan_root_with(100, |pid| {
            if pid == 100 {
                Ok(alive("workbuddy2api-core", Some(200)))
            } else {
                Ok(alive("workbuddy2api-core", Some(100)))
            }
        });
        assert_eq!(res, Ok(None));
    }
}

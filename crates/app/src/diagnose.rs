#![windows_subsystem = "windows"]
//! Standalone isolated host probe. Never calls the installer or modifies an existing session.
#[allow(dead_code)]
mod platform;
use anyhow::{bail, Context, Result};
use scb_core::{w, Discovery, Installation};
use serde_json::{json, Value};
use std::{
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use windows::{
    core::{PCWSTR, PWSTR},
    Win32::{
        Foundation::*,
        System::{Registry::*, Threading::*},
    },
};
include!(concat!(env!("OUT_DIR"), "/payload.rs"));
const PROG: &str = "SecureCRTBridge.Diagnostic";
const CLSID: &str = "{72599488-7997-4D79-9EF6-40130489082B}";

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let headless = args.iter().any(|a| a == "--headless");
    match run() {
        Ok((directory, report)) => {
            println!("{report}");
            if !headless {
                let status = if report["checks_passed"] == true {
                    "全部检查通过"
                } else {
                    "存在未通过项，请检查 summary.json"
                };
                platform::message(
                    &format!(
                        "隔离诊断已结束。\n\n报告目录：{}\n结果：{status}\n\n仅使用临时配置和本机模拟终端，没有修改现有登录配置或发送远程命令。",
                        directory.display()
                    ),
                    false,
                );
            }
        }
        Err(e) => {
            eprintln!("Diagnostic run failed");
            if !headless {
                platform::message(&format!("诊断未完成：{e:#}"), true);
            }
            std::process::exit(1);
        }
    }
}
struct Registration {
    keys: Vec<String>,
}
impl Registration {
    fn create(dll: &Path) -> Result<Self> {
        let class = format!("Software\\Classes\\CLSID\\{CLSID}");
        let prog = format!("Software\\Classes\\{PROG}");
        for key in [&class, &prog] {
            let mut h = HKEY::default();
            let status = unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    PCWSTR(w(key).as_ptr()),
                    None,
                    KEY_READ,
                    &mut h,
                )
            };
            if status == ERROR_SUCCESS {
                unsafe {
                    let _ = RegCloseKey(h);
                }
                bail!("Diagnostic registration already exists; left unchanged: {key}");
            }
            if status != ERROR_FILE_NOT_FOUND {
                status.ok()?;
            }
        }
        let registration = Self {
            keys: vec![class.clone(), prog.clone()],
        };
        platform::reg_set(&class, "", Some("SecureCRT isolated diagnostic"))?;
        platform::reg_set(
            &format!("{class}\\InprocServer32"),
            "",
            Some(&dll.to_string_lossy()),
        )?;
        platform::reg_set(
            &format!("{class}\\InprocServer32"),
            "ThreadingModel",
            Some("Apartment"),
        )?;
        platform::reg_set(&format!("{prog}\\CLSID"), "", Some(CLSID))?;
        platform::reg_set(&format!("{prog}\\OLEScript"), "", Some(""))?;
        Ok(registration)
    }
}
impl Drop for Registration {
    fn drop(&mut self) {
        for key in self.keys.iter().rev() {
            unsafe {
                let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(w(key).as_ptr()));
            }
        }
    }
}
fn quote(arg: &str) -> String {
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in arg.chars() {
        if c == '\\' {
            slashes += 1;
        } else {
            if c == '"' {
                out.push_str(&"\\".repeat(slashes * 2 + 1));
            } else {
                out.push_str(&"\\".repeat(slashes));
            }
            slashes = 0;
            out.push(c);
        }
    }
    out.push_str(&"\\".repeat(slashes * 2));
    out.push('"');
    out
}
fn spawn_isolated(exe: &Path, config: &Path, extra: &[String]) -> Result<platform::Handle> {
    unsafe {
        // No /T and Single Instance=0: this invocation owns a separate process.
        let mut args = vec![
            exe.to_string_lossy().to_string(),
            "/F".into(),
            config.to_string_lossy().to_string(),
        ];
        args.extend_from_slice(extra);
        let command = args.iter().map(|s| quote(s)).collect::<Vec<_>>().join(" ");
        let mut command = w(command);
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            dwFlags: STARTF_USESHOWWINDOW,
            wShowWindow: 0,
            ..Default::default()
        };
        let mut info = PROCESS_INFORMATION::default();
        CreateProcessW(
            PCWSTR(w(exe).as_ptr()),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW,
            None,
            PCWSTR::null(),
            &startup,
            &mut info,
        )?;
        let _ = CloseHandle(info.hThread);
        Ok(platform::Handle(info.hProcess))
    }
}
fn display_server(listener: TcpListener, stop: Arc<AtomicBool>) -> Result<()> {
    use std::io::Write;
    listener.set_nonblocking(true)?;
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((mut socket, _)) => {
                socket.set_nonblocking(false)?;
                socket.set_write_timeout(Some(Duration::from_millis(500)))?;
                for n in 0..150 {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if write!(socket, "SCB_DIAGNOSTIC_TICK_{n}\r\n").is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
// Never forward probe JSON wholesale. Even known fields can carry strings
// from older probes or malformed reports. Only export typed measurements.
fn shareable_probe(raw: &Value) -> Option<Value> {
    let mut report = json!({"ok": raw["ok"].as_bool()?});
    for key in [
        "checks_passed",
        "global_dispatch_ok",
        "connected",
        "original_synchronous",
        "connected_after",
    ] {
        if let Some(value) = raw[key].as_bool() {
            report[key] = value.into();
        }
    }
    for key in [
        "remote_commands_sent",
        "rows",
        "columns",
        "screen_char_count",
        "host_thread_health_ms",
        "sleep_ms",
        "original_display_updates",
        "async_display_updates",
    ] {
        if let Some(value) = raw[key].as_u64() {
            report[key] = value.into();
        }
    }
    for key in ["host_thread_health", "host_requests", "worker_requests"] {
        if let Some(ok) = raw[key]["ok"].as_bool() {
            let mut stats = json!({"ok": ok});
            for metric in ["completed", "elapsed_ms"] {
                if let Some(value) = raw[key][metric].as_u64() {
                    stats[metric] = value.into();
                }
            }
            report[key] = stats;
        }
    }
    Some(report)
}

fn case_summary(raw: Option<&Value>) -> Value {
    let report = raw.and_then(shareable_probe);
    json!({"probe_completed": report.is_some(), "report": report})
}

fn run_case(exe: &Path, root: &Path, discovery: &Discovery, logon: bool) -> Result<Value> {
    std::fs::create_dir_all(root.join("config/Sessions"))?;
    std::fs::write(root.join("config/Global.ini"),"D:\"Single Instance\"=00000000\r\nD:\"Show Connect Dialog\"=00000000\r\nD:\"Use Auto Session\"=00000000\r\n")?;
    let script = root.join("probe.scb");
    std::fs::write(
        &script,
        format!(
            "#$language = \"{PROG}\"\r\n#$interface = \"1.0\"\r\n{}\r\n",
            json!({"mode":"probe","test":if logon{"logon"}else{"startup"},"report_dir":root})
        ),
    )?;
    let display_stop = Arc::new(AtomicBool::new(false));
    let mut display_worker = None;
    let extra = if logon {
        std::fs::write(
            root.join("config/Sessions/Default.ini"),
            format!(
                "D:\"Use Script File\"=00000001\r\nS:\"Script Filename V2\"={}\r\n",
                script.display()
            ),
        )?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let stop = display_stop.clone();
        display_worker = Some(std::thread::spawn(move || display_server(listener, stop)));
        vec!["/TELNET".into(), "127.0.0.1".into(), port.to_string()]
    } else {
        std::fs::write(
            root.join("config/Sessions/Default.ini"),
            "D:\"Use Script File\"=00000000\r\n",
        )?;
        vec!["/SCRIPT".into(), script.to_string_lossy().to_string()]
    };
    let result = (|| -> Result<Value> {
        scb_core::save_json(&root.join("connection.json"), discovery)?;
        let child = spawn_isolated(exe, &root.join("config"), &extra)?;
        let start = Instant::now();
        let report_path = root.join("probe-report.json");
        while start.elapsed() < Duration::from_secs(15) {
            if report_path.exists() {
                break;
            }
            if unsafe { WaitForSingleObject(child.0, 50) } == WAIT_OBJECT_0 {
                break;
            }
        }
        // Only terminate the process created for this case; never existing SSH.
        if unsafe { WaitForSingleObject(child.0, 100) } != WAIT_OBJECT_0 {
            unsafe {
                TerminateProcess(child.0, 0)?;
                WaitForSingleObject(child.0, 1000);
            }
        }
        // The child can exit between the last existence check and the wait.
        let report = scb_core::load_json::<Value>(&report_path).ok();
        Ok(case_summary(report.as_ref()))
    })();
    display_stop.store(true, Ordering::Relaxed);
    if let Some(worker) = display_worker {
        let _ = worker.join();
    }
    if let Err(error) = std::fs::remove_file(root.join("connection.json")) {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(error).context("Could not remove temporary diagnostic connection file");
        }
    }
    result
}
fn run() -> Result<(PathBuf, Value)> {
    if ENGINE.is_empty() {
        bail!("Build release payload before running diagnostics");
    }
    let install = Installation::load().context("No installed SecureCRT location found")?;
    platform::validate_exe(&install.securecrt_exe)?;
    let base = std::env::current_exe()?
        .parent()
        .context("Missing output directory")?
        .join("diagnostic-results");
    let root = base.join(format!("{}-{}", scb_core::now_ms(), &scb_core::id()[..8]));
    std::fs::create_dir_all(&root)?;
    let dll = root.join("probe-engine.dll");
    std::fs::write(&dll, ENGINE)?;
    let registration = Registration::create(&dll)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let discovery = Discovery {
        version: scb_core::VERSION.into(),
        port: listener.local_addr()?.port(),
        token: scb_core::id(),
        epoch: scb_core::id(),
        pid: std::process::id(),
    };
    let state = Arc::new(Mutex::new(scb_core::broker::State::default()));
    let server_state = state.clone();
    let server_cfg = discovery.clone();
    let server =
        std::thread::spawn(move || scb_core::broker::serve(listener, server_cfg, server_state));
    let run_result = (|| -> Result<Value> {
        let startup = run_case(
            &install.securecrt_exe,
            &root.join("startup"),
            &discovery,
            false,
        )?;
        let logon = run_case(
            &install.securecrt_exe,
            &root.join("logon"),
            &discovery,
            true,
        )?;
        let passed = [&startup, &logon]
            .iter()
            .all(|case| case["report"]["ok"] == true && case["report"]["checks_passed"] == true);
        Ok(json!({"ok": true, "checks_passed": passed, "startup": startup, "logon": logon}))
    })();
    state
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .shutdown = true;
    let _ = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, discovery.port));
    let server_result = server
        .join()
        .map_err(|_| anyhow::anyhow!("Diagnostic server thread failed"));
    let run_result = run_result.and_then(|value| {
        server_result??;
        Ok(value)
    });
    drop(registration);
    // Keep local paths and unstructured errors out of the shareable file.
    let failed = json!({"ok":false,"checks_passed":false,"error":"Diagnostic run failed"});
    scb_core::save_json(
        &root.join("summary.json"),
        run_result.as_ref().unwrap_or(&failed),
    )?;
    Ok((root, run_result?))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn summary_only_includes_typed_probe_metrics() {
        let raw = json!({
            "ok": true, "checks_passed": false, "remote_commands_sent": 0,
            "columns": 80, "rows": "private text", "connected": ["private text"],
            "error": "private text", "directory": "private text", "extra": 12,
            "worker_requests": {"ok": false, "error": "private text", "completed": 3,
                                "elapsed_ms": {"detail": "private text"}},
            "host_requests": {"ok": true, "elapsed_ms": 1, "completed": 20},
            "host_thread_health": {"ok": "private text"}
        });
        assert_eq!(
            case_summary(Some(&raw)),
            json!({"probe_completed": true, "report": {
                "ok": true, "checks_passed": false, "remote_commands_sent": 0,
                "columns": 80, "worker_requests": {"ok": false, "completed": 3},
                "host_requests": {"ok": true, "elapsed_ms": 1, "completed": 20}
            }})
        );
    }

    #[test]
    fn missing_or_invalid_reports_do_not_signal_completion() {
        for raw in [None, Some(json!(null)), Some(json!({"ok": "true"}))] {
            assert_eq!(
                case_summary(raw.as_ref()),
                json!({"probe_completed": false, "report": null})
            );
        }
        let failure = json!({"ok": false, "error": "private text"});
        assert_eq!(
            case_summary(Some(&failure)),
            json!({"probe_completed": true, "report": {"ok": false}})
        );
    }

    #[test]
    fn quotes_windows_arguments() {
        assert_eq!(quote("C:\\test dir\\"), "\"C:\\test dir\\\\\"");
        assert_eq!(quote("a\"b"), "\"a\\\"b\"");
    }
}

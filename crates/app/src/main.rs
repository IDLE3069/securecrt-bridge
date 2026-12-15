#![windows_subsystem = "windows"]
mod installer;
mod installer_ui;
mod platform;
mod setup;
mod skills;
mod tray;
use anyhow::{bail, Context, Result};
use scb_core::{http, Discovery, Installation};
use serde_json::{json, Value};
use std::{
    net::{Ipv4Addr, TcpListener},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
include!(concat!(env!("OUT_DIR"), "/payload.rs"));
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|s| s == "--nsis") {
        if let Err(error) = setup::entry(&args) {
            setup::log(&format!("ERROR: {error:#}"));
            std::process::exit(1);
        }
        return;
    }
    let gui = args.is_empty() || args.iter().any(|s| s == "--gui");
    if let Err(e) = run(&args) {
        let value = json!({"ok":false,"error":format!("{e:#}")});
        eprintln!("{}", value);
        if gui {
            platform::message(&format!("{e:#}"), true);
        }
        std::process::exit(1);
    }
}
fn option<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}
fn output(value: Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(&value)?);
    if value["ok"] == false {
        bail!("Local API reported failure");
    }
    Ok(())
}
fn local(method: &str, path: &str, v: &Value) -> Result<Value> {
    http::call(
        &Discovery::load().context("Bridge is not running. Launch securecrt-bridge.exe start")?,
        method,
        path,
        v,
    )
}
fn run(args: &[String]) -> Result<()> {
    let command = args.first().map(String::as_str).unwrap_or("install");
    if args.is_empty()
        || (matches!(command, "install" | "repair" | "uninstall")
            && args.iter().any(|a| a == "--gui"))
    {
        return installer_ui::run(args);
    }
    match command {
        "setup" => installer_ui::run(args),
        "setup-export" | "setup-validate" | "setup-apply" => output(setup::run(command, args)?),
        "--installer-self-test" => output(installer_ui::self_test()?),
        "install" | "repair" => output(installer::install(args, command == "repair")?),
        "uninstall" => output(installer::uninstall(args)?),
        "detect" => output(
            json!({"ok":true,"candidates":installer::detect(),"skill_clients":skills::discover(Installation::load_optional()?.as_ref())}),
        ),
        "serve" => serve(
            !args.iter().any(|a| a == "--no-tray"),
            option(args, "--ready-event"),
        ),
        "start" => {
            start()?;
            output(json!({"ok":true,"started":true}))
        }
        "stop" => {
            platform::stop_server()?;
            output(json!({"ok":true}))
        }
        "status" | "health" => output(local("GET", "/health", &json!({}))?),
        "sessions" => output(local("GET", "/sessions", &json!({}))?),
        "attach" => {
            let id = args.get(1).context("attach SESSION_ID --owner CHAT_ID")?;
            let owner = option(args, "--owner").context("Provide --owner CHAT_ID")?;
            let connection = Discovery::load()?;
            scb_core::channel::run(
                id,
                owner,
                &mut std::io::stdin().lock(),
                &mut std::io::stdout().lock(),
                |method, path, body| http::call(&connection, method, path, body),
            )
        }
        "doctor" => {
            let install = Installation::load().ok();
            let connection = Discovery::load().ok();
            let health = connection
                .as_ref()
                .and_then(|d| http::call(d, "GET", "/health", &json!({})).ok());
            output(
                json!({"ok":true,"version":scb_core::VERSION,"installation":install,"data_directory":scb_core::data_dir(),"port":connection.map(|d|d.port),"health":health,"securecrt_processes":platform::securecrt_processes().ok(),"engine_registered":platform::reg_get(windows::Win32::System::Registry::HKEY_CURRENT_USER,&format!("Software\\Classes\\CLSID\\{}\\InprocServer32",scb_core::ENGINE_CLSID),"")}),
            )
        }
        "pause" | "resume" => {
            let path = if let Some(id) = args.get(1).filter(|v| !v.starts_with('-')) {
                format!("/sessions/{id}/pause")
            } else {
                "/pause".into()
            };
            output(local("POST", &path, &json!({"paused":command=="pause"}))?)
        }
        "result" => output(local(
            "GET",
            &format!("/jobs/{}", args.get(1).context("result REQUEST_ID")?),
            &json!({}),
        )?),
        "screen" => output(local(
            "GET",
            &format!(
                "/sessions/{}/screen",
                args.get(1).context("screen SESSION_ID")?
            ),
            &json!({}),
        )?),
        "claim" | "release" | "acknowledge" => {
            let id = args.get(1).context("Provide SESSION_ID")?;
            let owner = option(args, "--owner").context("Provide --owner CHAT_ID")?;
            output(local(
                "POST",
                &format!("/sessions/{id}/{command}"),
                &json!({"owner":owner}),
            )?)
        }
        "exec" | "input" | "interrupt" => {
            let id = args.get(1).context("Provide SESSION_ID")?;
            let owner = option(args, "--owner").context("Provide --owner CHAT_ID")?;
            let text = if command == "interrupt" {
                option(args, "--job")
                    .context("Provide --job ORIGINAL_REQUEST_ID")?
                    .to_owned()
            } else if let Some(file) = option(args, "--file") {
                std::fs::read_to_string(file)?
            } else if args.iter().any(|a| a == "--stdin") {
                use std::io::Read;
                let mut text = String::new();
                std::io::stdin().take(32769).read_to_string(&mut text)?;
                text
            } else {
                option(
                    args,
                    if command == "exec" {
                        "--command"
                    } else {
                        "--text"
                    },
                )
                .context("Provide --command TEXT / --text TEXT, --file PATH, or --stdin")?
                .to_owned()
            };
            let timeout = option(args, "--timeout")
                .unwrap_or("30")
                .parse::<u64>()?
                .clamp(1, 300);
            let request_id = option(args, "--request-id")
                .map(String::from)
                .unwrap_or_else(scb_core::id);
            // Print the id before dispatch, so even a failed HTTP response is recoverable.
            eprintln!("request_id={request_id}");
            let mut p = json!({"owner":owner,"request_id":request_id,"timeout_seconds":timeout});
            p[match command {
                "exec" => "command",
                "interrupt" => "job_id",
                _ => "text",
            }] = text.into();
            let result = local("POST", &format!("/sessions/{id}/{command}"), &p)?;
            if result["ok"] != true {
                return output(result);
            }
            if args.iter().any(|s| s == "--async") {
                return output(result);
            }
            let end = Instant::now() + Duration::from_secs(timeout + 5);
            loop {
                let result = local("GET", &format!("/jobs/{request_id}"), &json!({}))?;
                if !matches!(result["status"].as_str(), Some("queued" | "running")) {
                    return output(result);
                }
                if Instant::now() >= end {
                    return output(
                        json!({"ok":false,"request_id":request_id,"error":"Result unresolved. Query result with this id; do not resend."}),
                    );
                }
                std::thread::sleep(Duration::from_millis(150));
            }
        }
        "help" | "--help" | "-h" => {
            println!("attach SESSION --owner CHAT\nKeeps one authorized process open. Send JSON lines on stdin: screen, exec, input, result, interrupt, acknowledge, close. Writes return request IDs; query result before proceeding.");
            println!("interrupt SESSION --owner CHAT --job ORIGINAL_REQUEST_ID [--request-id ID] [--async]\nSends Ctrl+C for your unknown job; inspect the fresh screen, then acknowledge.");
            println!("SecureCRT Bridge {}\ninstall [--path SecureCRT.exe] [--config Config] [--skills auto|none] [--skill-dir ABSOLUTE_DIR ...] | repair | uninstall\ndetect | start | stop | doctor | sessions | screen SESSION\nclaim SESSION --owner CHAT | release SESSION --owner CHAT\nexec SESSION --owner CHAT --command TEXT [--timeout 30] [--request-id ID] [--async]\ninput SESSION --owner CHAT --text TEXT | result REQUEST_ID\npause [SESSION] | resume [SESSION]\nCommand text may also be provided by --file UTF8_FILE or --stdin.",scb_core::VERSION);
            Ok(())
        }
        _ => bail!("Unknown command; use --help"),
    }
}
fn start() -> Result<()> {
    match std::fs::remove_file(scb_core::data_dir().join("stopped")) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let exe = match Installation::load_optional()? {
        Some(install) => install.install_dir.join("securecrt-bridge.exe"),
        None => std::env::current_exe()?,
    };
    scb_core::broker::start(&exe)?;
    Ok(())
}
fn serve(show_tray: bool, ready_event: Option<&str>) -> Result<()> {
    use windows::{
        core::PCWSTR,
        Win32::{Foundation::*, System::Threading::*, UI::WindowsAndMessaging::*},
    };
    let ready = ready_event
        .map(|name| unsafe {
            OpenEventW(
                EVENT_MODIFY_STATE,
                false,
                PCWSTR(scb_core::w(name).as_ptr()),
            )
            .map(platform::Handle)
        })
        .transpose()?;
    if scb_core::data_dir().join("stopped").try_exists()? {
        return Ok(());
    }
    let Some(_mutex) = platform::singleton()? else {
        anyhow::ensure!(
            local("GET", "/health", &json!({}))?["ok"] == true,
            "Existing service is not ready"
        );
        if let Some(ready) = ready {
            unsafe {
                SetEvent(ready.0)?;
            }
        }
        return Ok(());
    };
    platform::private_directory(&scb_core::data_dir())?;
    let preferences = scb_core::data_dir().join("preferences.json");
    let mut state = scb_core::broker::State::default();
    if let Some(value) = scb_core::load_optional_json::<Value>(&preferences)? {
        state.paused = value["paused"]
            .as_bool()
            .context("Invalid pause preference")?;
    }
    state.persist_preferences_at(preferences);
    let listener = (18765..18800)
        .find_map(|port| TcpListener::bind((Ipv4Addr::LOCALHOST, port)).ok())
        .context("No available loopback port")?;
    let cfg = Discovery {
        version: scb_core::VERSION.into(),
        port: listener.local_addr()?.port(),
        token: format!("{}{}", scb_core::id(), scb_core::id()),
        epoch: scb_core::id(),
        pid: std::process::id(),
    };
    let shared = Arc::new(Mutex::new(state));
    let server_state = shared.clone();
    let saved = cfg.clone();
    // PostThreadMessage requires an existing message queue, even before the tray window opens.
    let ui_thread = unsafe {
        let mut message = MSG::default();
        if show_tray {
            let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
        }
        GetCurrentThreadId()
    };
    scb_core::save_json(&scb_core::data_dir().join("connection.json"), &cfg)?;
    unsafe {
        ReleaseMutex(_mutex.0)?;
    }
    let result = (|| -> Result<()> {
        if let Some(ready) = ready {
            unsafe {
                SetEvent(ready.0)?;
            }
        }
        let server = std::thread::spawn(move || {
            let result = scb_core::broker::serve(listener, cfg, server_state);
            if show_tray {
                unsafe {
                    let _ = PostThreadMessageW(ui_thread, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
            result
        });
        let tray_result = if show_tray {
            tray::run(shared.clone(), saved.clone())
        } else {
            Ok(())
        };
        if show_tray {
            // A tray setup error or external close must also release the listener.
            shared.lock().unwrap_or_else(|e| e.into_inner()).shutdown = true;
            let _ = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, saved.port));
        }
        let server_result = server
            .join()
            .map_err(|_| anyhow::anyhow!("Server thread failed"))?;
        tray_result?;
        server_result
    })();
    if Discovery::load().is_ok_and(|d| d.epoch == saved.epoch) {
        let _ = std::fs::remove_file(scb_core::data_dir().join("connection.json"));
    }
    result
}

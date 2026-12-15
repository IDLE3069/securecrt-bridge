use crate::{
    diagnostics::summary,
    dispatch::{string, Dispatch},
};
use anyhow::{bail, Context, Result};
use scb_core::{http, now_ms, Installation};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use windows::{
    core::{w, Interface},
    Win32::System::{
        Com::IDispatch,
        Diagnostics::Debug::ActiveScript::{IActiveScriptSite, SCRIPTINFO_IUNKNOWN},
    },
};

// Logon scripts enter with Synchronous=true. A resident actor must let received
// data reach the user's window while idle. Restore display even on early errors.
struct IdleDisplay<'a>(Dispatch, &'a crate::diagnostics::Trace);
impl<'a> IdleDisplay<'a> {
    fn begin(screen: &Dispatch, trace: &'a crate::diagnostics::Trace) -> Result<Self> {
        screen.set("Synchronous", false)?;
        Ok(Self(screen.clone(), trace))
    }
}
impl Drop for IdleDisplay<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.0.set("Synchronous", false) {
            self.1
                .event("terminal.cleanup", &format!("display: {}", summary(&error)));
        }
    }
}

pub fn run(
    site: &IActiveScriptSite,
    stop: &AtomicBool,
    trace: &crate::diagnostics::Trace,
) -> Result<()> {
    let stopped = scb_core::data_dir().join("stopped");
    if stopped.try_exists()? || stop.load(Ordering::Relaxed) {
        return Ok(());
    }
    let sid = format!("{}-{}", std::process::id(), scb_core::id());
    let mut tab = None;
    let mut session = None;
    let mut connection: Option<scb_core::Discovery> = None;
    let mut pending = None;
    let mut busy = false;
    let mut was_connected = false;
    let mut retries = 0;
    let result = loop {
        let mut display = None;
        let attempt = (|| -> Result<()> {
            if stop.load(Ordering::Relaxed) || stopped.try_exists()? {
                return Ok(());
            }
            let mut unk = None;
            unsafe {
                site.GetItemInfo(
                    w!("crt"),
                    SCRIPTINFO_IUNKNOWN,
                    &mut unk,
                    std::ptr::null_mut(),
                )?;
            }
            let crt = Dispatch(
                unk.context("SecureCRT did not expose crt")?
                    .cast::<IDispatch>()?,
            );
            if retries > 0 {
                // Pump cancellation while spacing recovery attempts; never block
                // the apartment with a thread sleep or start a second actor.
                crt.call("Sleep", vec![200i32.into()])?;
                if stop.load(Ordering::Relaxed) || stopped.try_exists()? {
                    return Ok(());
                }
            }
            if tab.is_none() {
                tab = Some(crt.object_call("GetScriptTab", vec![])?);
            }
            // Keep the original script tab across recovery and selection changes.
            let tab = tab.as_ref().unwrap();
            let screen = tab.obj("Screen")?;
            session = Some(tab.obj("Session")?);
            let session = session.as_ref().unwrap();
            display = Some(IdleDisplay::begin(&screen, trace)?);
            let install = Installation::load()?;
            let next = scb_core::broker::start(&install.install_dir.join("securecrt-bridge.exe"))?;
            if let Some(previous) = &connection {
                anyhow::ensure!(
                    previous.epoch == next.epoch || (!busy && pending.is_none()),
                    "Broker restarted while a command was unresolved; inspect its result before reconnecting"
                );
            }
            connection = Some(next);
            let cfg = connection.as_ref().unwrap();
            trace.event("terminal.attach", &format!("retry={retries}"));
            loop {
                if stop.load(Ordering::Relaxed) || stopped.try_exists()? {
                    return Ok(());
                }
                let connected = session.boolean("Connected")?;
                if was_connected && !connected {
                    return Ok(());
                }
                was_connected = connected;
                // Only the result receipt is retried. A command, including a
                // partially sent command, is never executed a second time.
                if let Some(result) = &pending {
                    let reported = http::call(cfg, "POST", "/actor/result", result)?;
                    anyhow::ensure!(
                        reported["ok"] == true,
                        "Command result rejected; query its request id before further input"
                    );
                    pending = None;
                }
                let rows = screen.int("Rows")?.clamp(1, 1000);
                let cols = screen.int("Columns")?.clamp(1, 2000);
                let snapshot = string(&screen.call(
                    "Get",
                    vec![1i32.into(), 1i32.into(), rows.into(), cols.into()],
                )?)?;
                let reply = http::call(
                    cfg,
                    "POST",
                    "/actor/poll",
                    &json!({
                        "id":sid, "title":tab.text("Caption")?, "connected":connected, "screen":snapshot
                    }),
                )?;
                anyhow::ensure!(
                    reply["ok"] == true,
                    "Actor registration rejected by local broker"
                );
                let current = reply.get("busy").context("Broker omitted command state")?;
                anyhow::ensure!(
                    current.is_null() || current.is_string(),
                    "Invalid command state"
                );
                busy = current.is_string();
                if reply["job"].is_object() {
                    if stopped.try_exists()? || stop.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    busy = true;
                    let job = &reply["job"];
                    let executed = execute(&screen, job, stop, trace);
                    let result = match &executed {
                        Ok(value) => value.clone(),
                        Err(error) => {
                            trace.event(
                                "terminal.command",
                                &format!("result unknown: {}", summary(error)),
                            );
                            json!({"ok":false,"outcome":"unknown","error":"Terminal operation failed; inspect screen before taking further action"})
                        }
                    };
                    pending = Some(json!({"id":job["id"],"session":sid,"result":result}));
                    executed?;
                }
                // SecureCRT exposes no command-arrival callback. Sleep pumps its
                // STA messages while this logon script is resident.
                crt.call("Sleep", vec![200i32.into()])?;
                if retries > 0 {
                    trace.event("terminal.recovered", &format!("retry={retries}"));
                    retries = 0;
                }
            }
        })();
        let outcome = finish_run(
            attempt,
            stop,
            || {
                if stopped.try_exists()? {
                    return Ok(false);
                }
                session
                    .as_ref()
                    .context("Session unavailable")?
                    .boolean("Connected")
            },
            trace,
        );
        // Restoring the display can re-enter Close. Preserve the outcome
        // determined before cleanup and stop any further recovery attempts.
        drop(display);
        if stop.load(Ordering::Relaxed) {
            break outcome;
        }
        match outcome {
            Ok(()) => break Ok(()),
            Err(error) => {
                trace.event(
                    "terminal.recovery",
                    &format!("retry={retries}/3 failed: {}", summary(&error)),
                );
                if retries == 3 {
                    break Err(error.context("Bridge recovery failed after three retries"));
                }
                retries += 1;
            }
        }
    };
    // Teardown must not call an invalid tab to read its title or screen.
    if let Some(cfg) = connection.as_ref() {
        if let Err(error) = http::call(
            cfg,
            "POST",
            "/actor/poll",
            &json!({"id":sid,"connected":false}),
        ) {
            trace.event("terminal.cleanup", &format!("detach: {}", summary(&error)));
        }
    }
    trace.event("terminal.detached", "detached");
    result
}

pub(super) fn finish_run(
    result: Result<()>,
    stop: &AtomicBool,
    connected: impl FnOnce() -> Result<bool>,
    trace: &crate::diagnostics::Trace,
) -> Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(error) => {
            // Connected can re-enter InterruptScriptThread and then fail on the closing tab.
            if stop.load(Ordering::Relaxed)
                || matches!(connected(), Ok(false))
                || stop.load(Ordering::Relaxed)
            {
                trace.event(
                    "terminal.exit",
                    &format!("confirmed shutdown: {}", summary(&error)),
                );
                Ok(())
            } else {
                Err(error)
            }
        }
    }
}
fn execute(
    screen: &Dispatch,
    job: &Value,
    stop: &AtomicBool,
    trace: &crate::diagnostics::Trace,
) -> Result<Value> {
    let deadline = job["deadline"].as_u64().context("Missing deadline")?;
    if stop.load(Ordering::Relaxed) || now_ms() >= deadline {
        return Ok(
            json!({"ok":false,"outcome":"not_sent","error":"Cancelled or expired before dispatch"}),
        );
    }
    let p = &job["payload"];
    if let Some(text) = p["text"].as_str() {
        screen.call("Send", vec![text.into()])?;
        return Ok(json!({"ok":true,"sent":true}));
    }
    let command = p["command"].as_str().context("Missing command")?;
    let id = job["id"].as_str().context("Missing id")?;
    let (wire, begin, end) = scb_core::frame_command(command, id);
    let old_sync = screen.boolean("Synchronous")?;
    let old_ignore = screen.boolean("IgnoreEscape")?;
    screen.set("Synchronous", true)?;
    let result = (|| {
        screen.set("IgnoreEscape", true)?;
        // Setting COM properties may re-enter the host and deliver cancellation.
        if stop.load(Ordering::Relaxed) || now_ms() >= deadline {
            return Ok(
                json!({"ok":false,"outcome":"not_sent","error":"Cancelled or expired before dispatch"}),
            );
        }
        screen.call("Send", vec![wire.as_str().into()])?;
        let before = read_until(screen, &begin, deadline, stop)?;
        if !before.1 {
            return Ok(
                json!({"ok":false,"outcome":"unknown","error":"Start marker timeout; command may still be running"}),
            );
        }
        let (output, matched) = read_until(screen, &format!("{end}:"), deadline, stop)?;
        if !matched {
            return Ok(
                json!({"ok":false,"outcome":"unknown","error":"Completion timeout; no automatic interrupt or retry","output":output}),
            );
        }
        let (code, finished) = read_until(screen, "\n", deadline, stop)?;
        let exit_code = if finished {
            Some(code.trim().parse::<i32>()?)
        } else {
            None
        };
        Ok(
            json!({"ok":finished,"output":output.trim_start_matches(['\r','\n']),"exit_code":exit_code,"outcome":if finished{"completed"}else{"unknown"}}),
        )
    })();
    let mut restored = Ok(());
    for (name, value) in [("IgnoreEscape", old_ignore), ("Synchronous", old_sync)] {
        if let Err(error) = screen.set(name, value) {
            trace.event(
                "terminal.cleanup",
                &format!("restore {name}: {}", summary(&error)),
            );
            restored = Err(error);
        }
    }
    result.and_then(|value| {
        restored?;
        Ok(value)
    })
}
fn read_until(
    screen: &Dispatch,
    marker: &str,
    deadline: u64,
    stop: &AtomicBool,
) -> Result<(String, bool)> {
    let remaining = deadline.saturating_sub(now_ms());
    if remaining == 0 || stop.load(Ordering::Relaxed) {
        return Ok((String::new(), false));
    }
    // SecureCRT ReadString discards its partial capture and returns an empty
    // string on timeout. Retrying in one-second slices loses earlier output.
    // One call spans the remaining command deadline, as in the proven prototype.
    let seconds = remaining.div_ceil(1000).clamp(1, 300) as i32;
    let output = string(&screen.call("ReadString", vec![marker.into(), seconds.into()])?)?;
    if output.len() > 1024 * 1024 {
        bail!("Output limit exceeded; result unknown");
    }
    Ok((output, screen.int("MatchIndex")? != 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};
    use windows::{
        core::*,
        Win32::{
            Foundation::E_NOTIMPL,
            System::{Com::*, Diagnostics::Debug::ActiveScript::*, Variant::VARIANT},
        },
    };
    #[derive(Default)]
    struct Data {
        sent: Vec<String>,
        sync: bool,
        ignore: bool,
        reads: usize,
        delayed: bool,
        matched: bool,
        force_timeout: bool,
        sleep_exception: bool,
        cancel_on_sync: Option<std::sync::Arc<AtomicBool>>,
        connected: bool,
        finish: Option<std::sync::Arc<AtomicBool>>,
        engine: Option<windows::Win32::System::Diagnostics::Debug::ActiveScript::IActiveScript>,
        send_error: bool,
        get_errors: usize,
        tab_requests: usize,
        sleep_deadline: Option<std::time::Instant>,
    }
    #[implement(IDispatch)]
    struct Mock {
        data: Rc<RefCell<Data>>,
    }
    const NAMES: [&str; 14] = [
        "Send",
        "Synchronous",
        "IgnoreEscape",
        "ReadString",
        "MatchIndex",
        "Sleep",
        "Get",
        "GetScriptTab",
        "Screen",
        "Session",
        "Connected",
        "Rows",
        "Columns",
        "Caption",
    ];
    impl IDispatch_Impl for Mock_Impl {
        fn GetTypeInfoCount(&self) -> windows::core::Result<u32> {
            Ok(0)
        }
        fn GetTypeInfo(&self, _: u32, _: u32) -> windows::core::Result<ITypeInfo> {
            Err(E_NOTIMPL.into())
        }
        fn GetIDsOfNames(
            &self,
            _: *const GUID,
            names: *const PCWSTR,
            count: u32,
            _: u32,
            ids: *mut i32,
        ) -> windows::core::Result<()> {
            unsafe {
                assert_eq!(count, 1);
                let name = (*names).to_string()?;
                *ids = NAMES.iter().position(|s| *s == name).unwrap() as i32;
            }
            Ok(())
        }
        fn Invoke(
            &self,
            id: i32,
            _: *const GUID,
            _: u32,
            flags: DISPATCH_FLAGS,
            p: *const DISPPARAMS,
            result: *mut VARIANT,
            exception: *mut EXCEPINFO,
            _: *mut u32,
        ) -> windows::core::Result<()> {
            unsafe {
                let p = &*p;
                let args = if p.cArgs == 0 {
                    &[]
                } else {
                    std::slice::from_raw_parts(p.rgvarg, p.cArgs as usize)
                };
                let mut data = self.data.borrow_mut();
                if NAMES[id as usize] == "Sleep" && data.sleep_exception {
                    if !exception.is_null() {
                        (*exception).bstrSource =
                            std::mem::ManuallyDrop::new(BSTR::from("SecureCRT test host"));
                        (*exception).bstrDescription =
                            std::mem::ManuallyDrop::new(BSTR::from("test script cancelled"));
                        (*exception).scode = 0x80004004u32 as i32;
                    }
                    return Err(windows::Win32::Foundation::DISP_E_EXCEPTION.into());
                }
                let value = match NAMES[id as usize] {
                    "Send" => {
                        data.sent.push(string(&args[0]).unwrap());
                        if data.send_error {
                            data.send_error = false;
                            return Err(windows::Win32::Foundation::E_FAIL.into());
                        }
                        VARIANT::default()
                    }
                    "GetScriptTab" | "Screen" | "Session" => {
                        if NAMES[id as usize] == "GetScriptTab" {
                            data.tab_requests += 1;
                        }
                        let object: IDispatch = self.to_interface();
                        object.into()
                    }
                    "Connected" => data.connected.into(),
                    "Rows" => 24i32.into(),
                    "Columns" => 80i32.into(),
                    "Caption" => "fixture".into(),
                    "Get" => {
                        if data.get_errors > 0 {
                            data.get_errors -= 1;
                            return Err(windows::Win32::Foundation::E_FAIL.into());
                        }
                        "fixture$ ".into()
                    }
                    "Sleep" => {
                        if data
                            .sleep_deadline
                            .is_some_and(|deadline| std::time::Instant::now() >= deadline)
                        {
                            return Err(windows::core::Error::new(
                                windows::Win32::Foundation::E_FAIL,
                                "Fixture exceeded its runtime budget",
                            ));
                        }
                        if data
                            .finish
                            .as_ref()
                            .is_some_and(|ready| ready.load(Ordering::SeqCst))
                        {
                            data.engine.as_ref().unwrap().InterruptScriptThread(
                                0,
                                std::ptr::null(),
                                0,
                            )?;
                        }
                        VARIANT::default()
                    }
                    "Synchronous" | "IgnoreEscape" => {
                        let flag = if id == 1 {
                            &mut data.sync
                        } else {
                            &mut data.ignore
                        };
                        if flags == DISPATCH_PROPERTYPUT {
                            *flag = bool::try_from(&args[0])?;
                            if id == 1 && *flag {
                                if let Some(stop) = &data.cancel_on_sync {
                                    stop.store(true, Ordering::Relaxed);
                                }
                            }
                            VARIANT::default()
                        } else {
                            (*flag).into()
                        }
                    }
                    "ReadString" => {
                        let seconds = i32::try_from(&args[0])?;
                        assert!((1..=300).contains(&seconds));
                        let marker = string(&args[1]).unwrap();
                        data.reads += 1;
                        data.matched = true;
                        match data.reads {
                            1 => {
                                assert!(marker.ends_with("_BEGIN__"));
                                "echo\r\n".into()
                            }
                            2 => {
                                assert!(marker.ends_with("_END__:"));
                                if data.force_timeout || (data.delayed && seconds < 4) {
                                    data.matched = false;
                                    "".into()
                                } else if data.delayed {
                                    "\r\nBEFORE_DELAY\r\nAFTER_DELAY\r\n".into()
                                } else {
                                    "\r\n中文\r\nstderr\r\n".into()
                                }
                            }
                            3 => {
                                assert_eq!(marker, "\n");
                                "7\r".into()
                            }
                            _ => panic!("Capture must not retry after a destructive timeout"),
                        }
                    }
                    "MatchIndex" => i32::from(data.matched).into(),
                    _ => VARIANT::default(),
                };
                if !result.is_null() {
                    std::ptr::write(result, value);
                }
                Ok(())
            }
        }
    }
    #[test]
    fn native_dispatch_captures_unicode_exit_code_and_restores_screen() {
        let data = Rc::new(RefCell::new(Data::default()));
        let raw: IDispatch = Mock { data: data.clone() }.into();
        let screen = Dispatch(raw);
        let job = json!({"id":"test1","deadline":now_ms()+10000,"payload":{"command":"printf '中文'; exit 7"}});
        let result = execute(
            &screen,
            &job,
            &AtomicBool::new(false),
            &crate::diagnostics::Trace::new(),
        )
        .unwrap();
        assert_eq!(result["exit_code"], 7);
        assert_eq!(result["output"], "中文\r\nstderr\r\n");
        assert_eq!(data.borrow().sent.len(), 1);
        assert!(!data.borrow().sync);
        assert!(!data.borrow().ignore);
        assert!(!data.borrow().sent[0].contains("__SCB_test1_BEGIN__"));
    }
    #[test]
    fn expired_delivery_never_calls_send() {
        let data = Rc::new(RefCell::new(Data::default()));
        let raw: IDispatch = Mock { data: data.clone() }.into();
        let screen = Dispatch(raw);
        let job = json!({"id":"expired","deadline":now_ms()-1,"payload":{"text":"dangerous"}});
        assert_eq!(
            execute(
                &screen,
                &job,
                &AtomicBool::new(false),
                &crate::diagnostics::Trace::new()
            )
            .unwrap()["outcome"],
            "not_sent"
        );
        assert!(data.borrow().sent.is_empty());
    }
    #[test]
    fn cancelled_delivery_never_calls_send() {
        for payload in [json!({"text":"input"}), json!({"command":"pwd"})] {
            let data = Rc::new(RefCell::new(Data::default()));
            let raw: IDispatch = Mock { data: data.clone() }.into();
            let screen = Dispatch(raw);
            let job = json!({"id":"cancelled","deadline":now_ms()+10000,"payload":payload});
            assert_eq!(
                execute(
                    &screen,
                    &job,
                    &AtomicBool::new(true),
                    &crate::diagnostics::Trace::new()
                )
                .unwrap()["outcome"],
                "not_sent"
            );
            assert!(data.borrow().sent.is_empty());
        }
    }
    #[test]
    fn cancellation_during_host_preparation_does_not_send() {
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let data = Rc::new(RefCell::new(Data {
            cancel_on_sync: Some(stop.clone()),
            ..Default::default()
        }));
        let raw: IDispatch = Mock { data: data.clone() }.into();
        let screen = Dispatch(raw);
        let job = json!({"id":"cancelled","deadline":now_ms()+10000,"payload":{"command":"pwd"}});
        assert_eq!(
            execute(&screen, &job, &stop, &crate::diagnostics::Trace::new()).unwrap()["outcome"],
            "not_sent"
        );
        assert!(data.borrow().sent.is_empty());
        assert!(!data.borrow().sync);
        assert!(!data.borrow().ignore);
    }
    #[test]
    fn recovery_ctrl_c_is_sent_once_without_shell_framing_or_output_capture() {
        let data = Rc::new(RefCell::new(Data::default()));
        let raw: IDispatch = Mock { data: data.clone() }.into();
        let screen = Dispatch(raw);
        let job = json!({"id":"recovery","deadline":now_ms()+15000,"payload":{"text":"\u{3}","recovery_for":"original"}});
        let result = execute(
            &screen,
            &job,
            &AtomicBool::new(false),
            &crate::diagnostics::Trace::new(),
        )
        .unwrap();
        assert_eq!(result["sent"], true);
        assert_eq!(data.borrow().sent, vec!["\u{3}"]);
        assert_eq!(data.borrow().reads, 0);
        assert!(!data.borrow().sync);
    }
    #[test]
    fn delayed_output_keeps_the_prefix_and_timeout_never_retries() {
        for force_timeout in [false, true] {
            let data = Rc::new(RefCell::new(Data {
                delayed: true,
                force_timeout,
                ..Default::default()
            }));
            let raw: IDispatch = Mock { data: data.clone() }.into();
            let screen = Dispatch(raw);
            let result=execute(&screen,&json!({"id":"delay","deadline":now_ms()+10000,"payload":{"command":"printf BEFORE_DELAY; sleep 4; printf AFTER_DELAY"}}),&AtomicBool::new(false), &crate::diagnostics::Trace::new()).unwrap();
            if force_timeout {
                assert_eq!(result["outcome"], "unknown");
                assert_eq!(data.borrow().reads, 2);
            } else {
                assert_eq!(result["output"], "BEFORE_DELAY\r\nAFTER_DELAY\r\n");
                assert_eq!(result["outcome"], "completed");
            }
            assert_eq!(data.borrow().sent.len(), 1);
            assert!(!data.borrow().sync);
        }
    }
    #[test]
    fn logon_buffer_is_disabled_and_error_cleanup_restores_display() {
        let data = Rc::new(RefCell::new(Data {
            sync: true,
            ..Default::default()
        }));
        let raw: IDispatch = Mock { data: data.clone() }.into();
        let screen = Dispatch(raw);
        let operation = (|| -> anyhow::Result<()> {
            let trace = crate::diagnostics::Trace::new();
            let _display = IdleDisplay::begin(&screen, &trace)?;
            assert!(!data.borrow().sync);
            screen.set("Synchronous", true)?;
            bail!("Simulated host failure during command capture");
        })();
        assert!(operation.is_err());
        assert!(!data.borrow().sync);
        assert!(data.borrow().sent.is_empty());
    }

    #[test]
    fn dispatch_keeps_codes_without_host_text() {
        let data = Rc::new(RefCell::new(Data {
            sleep_exception: true,
            ..Default::default()
        }));
        let raw: IDispatch = Mock { data }.into();
        let error = Dispatch(raw)
            .call("Sleep", vec![200i32.into()])
            .err()
            .unwrap();
        let detail = summary(&error);
        assert!(detail.contains("Sleep"), "{detail}");
        assert!(!detail.contains("SecureCRT test host"), "{detail}");
        assert!(!detail.contains("test script cancelled"), "{detail}");
        assert!(detail.contains("80004004"), "{detail}");
        assert!(detail.contains("80020009"), "{detail}");
    }

    #[test]
    fn task_failure_requires_positive_exit_evidence() {
        let trace = crate::diagnostics::Trace::new();
        for connected in [Some(true), Some(false), None] {
            let result = finish_run(
                Err(anyhow::anyhow!("host failure")),
                &AtomicBool::new(false),
                || connected.ok_or_else(|| anyhow::anyhow!("host unavailable")),
                &trace,
            );
            if connected == Some(false) {
                assert!(result.is_ok());
            } else {
                assert!(result.is_err());
            }
        }
        assert!(finish_run(
            Err(anyhow::anyhow!("cancelled")),
            &AtomicBool::new(true),
            || panic!("Do not call a closing host after cancellation"),
            &trace
        )
        .is_ok());
        assert!(finish_run(
            Ok(()),
            &AtomicBool::new(false),
            || panic!("Successful task needs no extra COM call"),
            &trace
        )
        .is_ok());
    }

    #[test]
    fn cancellation_during_exit_probe_finishes_normally() {
        let trace = crate::diagnostics::Trace::new();
        for connected in [Some(true), None] {
            let stop = AtomicBool::new(false);
            let result = finish_run(
                Err(anyhow::anyhow!("Sleep failed while closing the tab")),
                &stop,
                || {
                    // A COM call can deliver InterruptScriptThread before it returns.
                    stop.store(true, Ordering::Relaxed);
                    connected.ok_or_else(|| anyhow::anyhow!("Connected object was destroyed"))
                },
                &trace,
            );
            assert!(
                result.is_ok(),
                "Confirmed cancellation became an error: {result:?}"
            );
        }
    }
    #[implement(IActiveScriptSite)]
    struct RuntimeSite {
        crt: IDispatch,
    }
    impl IActiveScriptSite_Impl for RuntimeSite_Impl {
        fn GetLCID(&self) -> windows::core::Result<u32> {
            Ok(0)
        }
        fn GetItemInfo(
            &self,
            _: &PCWSTR,
            _: u32,
            out: OutRef<IUnknown>,
            _: OutRef<ITypeInfo>,
        ) -> windows::core::Result<()> {
            out.write(Some(self.crt.cast()?))
        }
        fn GetDocVersionString(&self) -> windows::core::Result<BSTR> {
            Ok(BSTR::from("fixture"))
        }
        fn OnScriptTerminate(
            &self,
            _: *const VARIANT,
            _: *const EXCEPINFO,
        ) -> windows::core::Result<()> {
            Ok(())
        }
        fn OnStateChange(
            &self,
            _: windows::Win32::System::Diagnostics::Debug::ActiveScript::SCRIPTSTATE,
        ) -> windows::core::Result<()> {
            Ok(())
        }
        fn OnScriptError(
            &self,
            _: Ref<windows::Win32::System::Diagnostics::Debug::ActiveScript::IActiveScriptError>,
        ) -> windows::core::Result<()> {
            Ok(())
        }
        fn OnEnterScript(&self) -> windows::core::Result<()> {
            Ok(())
        }
        fn OnLeaveScript(&self) -> windows::core::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn runtime_recovers_without_replaying_commands() {
        use std::{
            collections::BTreeSet,
            net::{Ipv4Addr, TcpListener, TcpStream},
            sync::Arc,
            time::Duration,
        };
        use windows::Win32::System::Diagnostics::Debug::ActiveScript::*;
        let Ok(case) = std::env::var("SCB_RECOVERY_FIXTURE") else {
            // A child process isolates each fixture's data directory from other
            // tests, including the normal cancellation tests running in parallel.
            for case in [
                "timeout",
                "poll",
                "intermittent",
                "exhausted",
                "host",
                "result",
                "report_exhausted",
                "command",
                "restart",
                "epoch",
                "cancel",
                "stop",
            ] {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "terminal::tests::runtime_recovers_without_replaying_commands",
                        "--nocapture",
                    ])
                    .env("SCB_RECOVERY_FIXTURE", case)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{case}: {}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        };
        let root = std::env::temp_dir().join(format!("scb-recovery-{}", scb_core::id()));
        std::fs::create_dir(&root).unwrap();
        std::env::set_var("SCB_DATA_DIR", &root);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let cfg = scb_core::Discovery {
            version: scb_core::VERSION.into(),
            port: address.port(),
            token: "fixture".into(),
            epoch: scb_core::id(),
            pid: std::process::id(),
        };
        scb_core::save_json(&root.join("connection.json"), &cfg).unwrap();
        scb_core::save_json(
            &root.join("installation.json"),
            &Installation {
                version: scb_core::VERSION.into(),
                install_dir: root.join("must-not-launch"),
                securecrt_exe: root.join("SecureCRT.exe"),
                launcher: root.join("SecureCRT.exe"),
                config_dir: root.join("Config"),
                skill_dir: Default::default(),
                skill_dirs: Some(vec![]),
            },
        )
        .unwrap();
        let finish = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(AtomicBool::new(false));
        let server_finish = finish.clone();
        let server_shutdown = shutdown.clone();
        let server_root = root.clone();
        let scenario = case.clone();
        let server = std::thread::spawn(move || {
            let mut state = scb_core::broker::State::default();
            let mut polls = 0;
            let mut health = 0;
            let mut receipts = Vec::new();
            let mut actors = BTreeSet::new();
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                if server_shutdown.load(Ordering::SeqCst) {
                    break;
                }
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let request = http::read(&mut stream).unwrap();
                let mut parts = request.first.split_whitespace();
                let method = parts.next().unwrap();
                let path = parts.next().unwrap();
                let body: Value = if request.body.is_empty() {
                    json!({})
                } else {
                    serde_json::from_slice(&request.body).unwrap()
                };
                let (mut status, mut reply) = state.request(method, path, body.clone());
                let mut lose_reply = false;
                if path == "/health" {
                    health += 1;
                }
                if path == "/actor/poll" && body["connected"] == true {
                    polls += 1;
                    let actor = body["id"].as_str().unwrap();
                    actors.insert(actor.to_owned());
                    if polls == 1
                        && matches!(
                            scenario.as_str(),
                            "poll" | "result" | "report_exhausted" | "command" | "epoch"
                        )
                    {
                        assert_eq!(
                            state
                                .request(
                                    "POST",
                                    &format!("/sessions/{actor}/claim"),
                                    json!({"owner":"fixture"})
                                )
                                .0,
                            200
                        );
                        assert_eq!(state.request("POST", &format!("/sessions/{actor}/exec"), json!({"owner":"fixture","request_id":"fixture-job","command":"printf fixture"})).0, 200);
                        (status, reply) = state.request(method, path, body.clone());
                    }
                    lose_reply = match scenario.as_str() {
                        "exhausted" => true,
                        "timeout" | "poll" | "restart" | "cancel" | "stop" => polls == 1,
                        "intermittent" => polls % 2 == 1,
                        _ => false,
                    };
                    if lose_reply && scenario == "timeout" {
                        std::thread::sleep(Duration::from_secs(3));
                    }
                    if lose_reply && scenario == "cancel" {
                        server_finish.store(true, Ordering::SeqCst);
                    }
                    if lose_reply && scenario == "stop" {
                        std::fs::write(server_root.join("stopped"), b"user").unwrap();
                    }
                    if (!lose_reply && matches!(scenario.as_str(), "timeout" | "poll" | "restart"))
                        || (scenario == "intermittent" && polls == 8)
                        || (matches!(scenario.as_str(), "result" | "command")
                            && !receipts.is_empty())
                    {
                        server_finish.store(true, Ordering::SeqCst);
                    }
                }
                if path == "/actor/result" {
                    receipts.push(body.clone());
                    lose_reply = scenario == "report_exhausted"
                        || (receipts.len() == 1 && matches!(scenario.as_str(), "result" | "epoch"));
                }
                if lose_reply && matches!(scenario.as_str(), "restart" | "epoch") {
                    let mut next = cfg.clone();
                    next.epoch = scb_core::id();
                    scb_core::save_json(&server_root.join("connection.json"), &next).unwrap();
                    state = scb_core::broker::State::default();
                }
                if !lose_reply {
                    http::respond(&mut stream, status, &reply).unwrap();
                }
            }
            (
                polls,
                health,
                receipts,
                actors,
                state.request("GET", "/jobs/fixture-job", json!({})).1,
            )
        });
        let data = Rc::new(RefCell::new(Data {
            connected: true,
            sleep_deadline: Some(std::time::Instant::now() + Duration::from_secs(15)),
            finish: Some(finish),
            send_error: case == "command",
            get_errors: if case == "host" { 4 } else { 0 },
            ..Default::default()
        }));
        let result = unsafe {
            let engine: IActiveScript = crate::Engine::new().into();
            data.borrow_mut().engine = Some(engine.clone());
            let parser: IActiveScriptParse64 = engine.cast().unwrap();
            parser.InitNew().unwrap();
            let crt: IDispatch = Mock { data: data.clone() }.into();
            let site: IActiveScriptSite = RuntimeSite { crt }.into();
            engine.SetScriptSite(&site).unwrap();
            engine.SetScriptState(SCRIPTSTATE_STARTED).unwrap();
            let result = parser.ParseScriptText(
                w!("{}"),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            data.borrow_mut().engine = None;
            engine.Close().unwrap();
            result
        };
        shutdown.store(true, Ordering::SeqCst);
        TcpStream::connect(address).unwrap();
        let (polls, health, receipts, actors, job) = server.join().unwrap();
        let log = crate::diagnostics::read();
        assert!(!log.contains("fixture-job"));
        assert!(!log.contains("request="));
        assert!(!log.contains("actor="));
        assert_eq!(
            data.borrow().tab_requests,
            1,
            "Recovery changed the original tab"
        );
        assert!(actors.len() <= 1, "Recovery created duplicate actors");
        assert!(!data.borrow().sync);
        assert!(!data.borrow().ignore);
        let failed = matches!(
            case.as_str(),
            "exhausted" | "host" | "report_exhausted" | "epoch"
        );
        assert_eq!(result.is_err(), failed, "{case}: {result:?}\n{log}");
        if failed {
            assert!(log.contains("retry=3/3 failed"), "{log}");
            assert_eq!(
                log.matches("stage=terminal.run failed:").count(),
                1,
                "{log}"
            );
            assert_eq!(health, 4);
        } else {
            assert!(!log.contains("stage=terminal.run failed:"), "{log}");
        }
        match case.as_str() {
            "exhausted" => assert_eq!(polls, 4),
            "poll" => {
                assert_eq!(polls, 2);
                assert_eq!(job["status"], "unknown");
            }
            "report_exhausted" => {
                assert_eq!(receipts.len(), 4);
                assert!(receipts.iter().all(|receipt| receipt == &receipts[0]));
                assert_eq!(data.borrow().sent.len(), 1);
            }
            "host" => assert_eq!(polls, 0),
            "cancel" | "stop" => {
                assert_eq!(polls, 1);
                assert_eq!(health, 1);
            }
            "result" => {
                assert_eq!(receipts.len(), 2);
                assert_eq!(receipts[0], receipts[1]);
                assert_eq!(data.borrow().sent.len(), 1);
                assert_eq!(job["status"], "done");
                assert_eq!(job["result"]["exit_code"], 7);
            }
            "command" => {
                assert_eq!(receipts.len(), 1);
                assert_eq!(data.borrow().sent.len(), 1);
                assert_eq!(job["status"], "unknown");
            }
            "epoch" => {
                assert_eq!(receipts.len(), 1);
                assert_eq!(polls, 1);
                assert_eq!(data.borrow().sent.len(), 1);
            }
            "intermittent" => {
                assert_eq!(polls, 8);
                assert_eq!(log.matches("stage=terminal.recovered").count(), 4);
            }
            "timeout" => assert!(log.contains("read response (2 s)"), "{log}"),
            _ => {}
        }
        if !matches!(
            case.as_str(),
            "result" | "report_exhausted" | "command" | "epoch"
        ) {
            assert!(data.borrow().sent.is_empty());
        }
        if !failed && !matches!(case.as_str(), "stop" | "cancel") {
            assert!(log.contains("stage=terminal.recovered"), "{log}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}

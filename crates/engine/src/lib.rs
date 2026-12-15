#![allow(non_snake_case)]
mod diagnostics;
mod dispatch;
mod probe;
mod script_dispatch;
mod terminal;
use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
use windows::{
    core::*,
    Win32::{
        Foundation::{
            CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_FAIL, E_INVALIDARG, E_NOTIMPL,
            E_POINTER,
        },
        System::{Com::*, Diagnostics::Debug::ActiveScript::*, Variant::VARIANT},
    },
};
const CLSID: GUID = GUID::from_u128(0x977cf644_46b4_42d1_acd2_bac5dcb5747c);
const PROBE_CLSID: GUID = GUID::from_u128(0x72599488_7997_4d79_9ef6_40130489082b);
static OBJECTS: AtomicUsize = AtomicUsize::new(0);
static LOCKS: AtomicUsize = AtomicUsize::new(0);
#[implement(IActiveScript, IActiveScriptParse64)]
struct Engine {
    site: RefCell<Option<IActiveScriptSite>>,
    state: Cell<SCRIPTSTATE>,
    code: RefCell<String>,
    started: Cell<bool>,
    stop: AtomicBool,
    trace: diagnostics::Trace,
    globals: IDispatch,
}
impl Engine {
    fn new() -> Self {
        OBJECTS.fetch_add(1, Ordering::SeqCst);
        let trace = diagnostics::Trace::new();
        trace.event("engine.create", "created");
        Self {
            site: RefCell::new(None),
            state: Cell::new(SCRIPTSTATE_UNINITIALIZED),
            code: RefCell::new(String::new()),
            started: Cell::new(false),
            stop: AtomicBool::new(false),
            trace,
            globals: script_dispatch::ScriptGlobals.into(),
        }
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        self.trace.event("engine.drop", "released");
        OBJECTS.fetch_sub(1, Ordering::SeqCst);
    }
}
impl Engine_Impl {
    fn run(&self) -> Result<()> {
        if self.started.get()
            || self.stop.load(Ordering::Relaxed)
            || self.code.borrow().trim().is_empty()
        {
            return Ok(());
        }
        self.started.set(true);
        let site = self.trace.checked(
            "engine.site",
            self.site
                .borrow()
                .clone()
                .ok_or_else(|| Error::from_hresult(E_FAIL)),
        )?;
        let code = self.code.borrow().clone();
        let metadata: serde_json::Value = self.trace.checked(
            "entry.decode",
            serde_json::from_str(&code).map_err(|e| {
                Error::new(
                    E_FAIL,
                    format!(
                        "Invalid bridge entry descriptor at line {} column {} ({:?})",
                        e.line(),
                        e.column(),
                        e.classify()
                    ),
                )
            }),
        )?;
        self.trace.event("entry.decode", "accepted");
        if metadata["mode"] == "probe" {
            unsafe {
                site.OnEnterScript()?;
            }
            let engine: IActiveScript = self.to_interface();
            let result = probe::run(&site, &metadata, &engine);
            unsafe {
                let _ = self
                    .trace
                    .checked("host.leave_script", site.OnLeaveScript());
                let _ = self.trace.checked(
                    "host.terminate_script",
                    site.OnScriptTerminate(std::ptr::null(), std::ptr::null()),
                );
            }
            return result.map_err(|_| {
                Error::new(
                    E_FAIL,
                    "Diagnostic probe failed; inspect its isolated report",
                )
            });
        }
        if let Some(path) = metadata["previous_script"].as_str() {
            if !path.is_empty() {
                self.trace.checked("previous_script", unsafe {
                    run_previous(&site, path, &self.trace)
                })?;
            }
        }
        unsafe {
            self.trace
                .checked("host.enter_script", site.OnEnterScript())?;
        }
        self.trace.event("terminal.start", "starting");
        let result = terminal::run(&site, &self.stop, &self.trace);
        // Classify failures before calling the host's teardown callbacks.
        let result = finish_terminal_run(result, &self.trace);
        unsafe {
            let _ = self
                .trace
                .checked("host.leave_script", site.OnLeaveScript());
            let _ = self.trace.checked(
                "host.terminate_script",
                site.OnScriptTerminate(std::ptr::null(), std::ptr::null()),
            );
        }
        result?;
        self.trace.event("engine.complete", "finished");
        Ok(())
    }
}
fn finish_terminal_run(result: anyhow::Result<()>, trace: &diagnostics::Trace) -> Result<()> {
    result.map_err(|error| {
        trace.event(
            "terminal.run",
            &format!("failed: {}", diagnostics::summary(&error)),
        );
        Error::new(E_FAIL, "SecureCRT Bridge stopped; see diagnostics.log")
    })
}
unsafe fn run_previous(
    site: &IActiveScriptSite,
    path: &str,
    trace: &diagnostics::Trace,
) -> Result<()> {
    let bytes = std::fs::read(path)
        .map_err(|_| Error::new(E_FAIL, "Original logon script could not be read"))?;
    let (text, _) = scb_core::config::decode(&bytes)
        .map_err(|_| Error::new(E_FAIL, "Original script encoding unsupported"))?;
    let lang = text
        .lines()
        .find(|l| l.trim_start().starts_with("#$language"))
        .and_then(|l| l.split('"').nth(1))
        .ok_or_else(|| Error::new(E_FAIL, "Original script has no language header"))?;
    if lang == scb_core::ENGINE_PROGID {
        return Err(Error::new(E_FAIL, "Recursive bridge script"));
    }
    let wlang = scb_core::w(lang);
    let clsid = trace.checked(
        "previous.resolve_engine",
        CLSIDFromProgID(PCWSTR(wlang.as_ptr())),
    )?;
    let engine: IActiveScript = trace.checked(
        "previous.create_engine",
        CoCreateInstance(&clsid, None, CLSCTX_INPROC_SERVER),
    )?;
    // Close the nested engine on every path, including setup or parse failure.
    let result = (|| -> Result<()> {
        trace.checked("previous.set_site", engine.SetScriptSite(site))?;
        let parser: IActiveScriptParse64 = trace.checked("previous.get_parser", engine.cast())?;
        trace.checked("previous.init_parser", parser.InitNew())?;
        trace.checked(
            "previous.add_crt",
            engine.AddNamedItem(
                w!("crt"),
                SCRIPTITEM_ISVISIBLE | SCRIPTITEM_ISSOURCE | SCRIPTITEM_GLOBALMEMBERS,
            ),
        )?;
        let body = text
            .lines()
            .filter(|l| !l.trim_start().starts_with("#$"))
            .collect::<Vec<_>>()
            .join("\r\n");
        let wide = scb_core::w(body);
        let mut exception = dispatch::ExceptionInfo::default();
        let parsed = parser.ParseScriptText(
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            0,
            0,
            SCRIPTTEXT_ISVISIBLE,
            std::ptr::null_mut(),
            &mut exception.0,
        );
        trace.checked(
            "previous.parse_text",
            parsed.map_err(|e| {
                let code = e.code();
                let failure = exception.failure("ParseScriptText", e);
                trace.event("previous.parse_text", &failure.to_string());
                Error::new(code, "Previous script parse failed")
            }),
        )?;
        trace.checked(
            "previous.start",
            engine.SetScriptState(SCRIPTSTATE_CONNECTED),
        )
    })();
    let _ = engine.Close();
    result
}
impl IActiveScript_Impl for Engine_Impl {
    fn SetScriptSite(&self, site: Ref<IActiveScriptSite>) -> Result<()> {
        *self.site.borrow_mut() = Some(self.trace.checked("engine.set_site", site.ok())?.clone());
        self.trace.event("engine.set_site", "accepted");
        Ok(())
    }
    fn GetScriptSite(&self, iid: *const GUID, out: *mut *mut c_void) -> Result<()> {
        if iid.is_null() || out.is_null() {
            return Err(E_POINTER.into());
        }
        let site = self.site.borrow();
        unsafe {
            site.as_ref()
                .ok_or_else(|| Error::from_hresult(E_FAIL))?
                .query(iid, out)
                .ok()
        }
    }
    fn SetScriptState(&self, state: SCRIPTSTATE) -> Result<()> {
        self.state.set(state);
        if state == SCRIPTSTATE_CLOSED || state == SCRIPTSTATE_DISCONNECTED {
            self.stop.store(true, Ordering::Relaxed);
        }
        self.trace
            .event("engine.state", &format!("state={}", state.0));
        // Host callbacks may re-enter Close; do not retain a RefCell borrow.
        let site = self.site.borrow().clone();
        if let Some(site) = site {
            unsafe {
                self.trace
                    .checked("host.state_change", site.OnStateChange(state))?;
            }
        }
        if state == SCRIPTSTATE_CONNECTED || state == SCRIPTSTATE_STARTED {
            self.run()?;
        }
        Ok(())
    }
    fn GetScriptState(&self) -> Result<SCRIPTSTATE> {
        Ok(self.state.get())
    }
    fn Close(&self) -> Result<()> {
        self.stop.store(true, Ordering::Relaxed);
        self.trace.event("engine.close", "host requested close");
        self.state.set(SCRIPTSTATE_CLOSED);
        self.site.borrow_mut().take();
        Ok(())
    }
    fn AddNamedItem(&self, _: &PCWSTR, _: u32) -> Result<()> {
        Ok(())
    }
    fn AddTypeLib(&self, _: *const GUID, _: u32, _: u32, _: u32) -> Result<()> {
        Ok(())
    }
    fn GetScriptDispatch(&self, name: &PCWSTR) -> Result<IDispatch> {
        self.trace.event("engine.get_script_dispatch", "requested");
        if !name.is_null() && unsafe { *name.0 } != 0 {
            return self
                .trace
                .checked("engine.get_script_dispatch", Err(E_INVALIDARG.into()));
        }
        Ok(self.globals.clone())
    }
    fn GetCurrentScriptThreadID(&self) -> Result<u32> {
        Ok(unsafe { windows::Win32::System::Threading::GetCurrentThreadId() })
    }
    fn GetScriptThreadID(&self, id: u32) -> Result<u32> {
        Ok(id)
    }
    fn GetScriptThreadState(&self, _: u32) -> Result<SCRIPTTHREADSTATE> {
        Ok(
            if self.started.get() && !self.stop.load(Ordering::Relaxed) {
                SCRIPTTHREADSTATE_RUNNING
            } else {
                SCRIPTTHREADSTATE_NOTINSCRIPT
            },
        )
    }
    fn InterruptScriptThread(&self, _: u32, _: *const EXCEPINFO, _: u32) -> Result<()> {
        // This callback can arrive on another thread; signal before diagnostic I/O.
        self.stop.store(true, Ordering::Relaxed);
        self.trace
            .event("engine.interrupt", "host requested cancellation");
        Ok(())
    }
    fn Clone(&self) -> Result<IActiveScript> {
        Err(E_NOTIMPL.into())
    }
}
impl IActiveScriptParse64_Impl for Engine_Impl {
    fn InitNew(&self) -> Result<()> {
        self.trace.event("entry.init", "parser initialized");
        self.state.set(SCRIPTSTATE_INITIALIZED);
        Ok(())
    }
    fn AddScriptlet(
        &self,
        _: &PCWSTR,
        _: &PCWSTR,
        _: &PCWSTR,
        _: &PCWSTR,
        _: &PCWSTR,
        _: &PCWSTR,
        _: u64,
        _: u32,
        _: u32,
        _: *mut BSTR,
        _: *mut EXCEPINFO,
    ) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn ParseScriptText(
        &self,
        code: &PCWSTR,
        _: &PCWSTR,
        _: Ref<IUnknown>,
        _: &PCWSTR,
        _: u64,
        _: u32,
        _: u32,
        _: *mut VARIANT,
        _: *mut EXCEPINFO,
    ) -> Result<()> {
        if self.started.get() {
            return self.trace.checked(
                "entry.parse_text",
                Err(Error::new(E_FAIL, "Only one entry descriptor is supported")),
            );
        }
        self.trace.event("entry.parse_text", "received");
        let text = self.trace.checked(
            "entry.read_text",
            unsafe { code.to_string() }.map_err(Error::from),
        )?;
        *self.code.borrow_mut() = text
            .lines()
            .filter(|l| !l.trim_start().starts_with("#$"))
            .collect::<Vec<_>>()
            .join("\n");
        if self.state.get() == SCRIPTSTATE_CONNECTED || self.state.get() == SCRIPTSTATE_STARTED {
            self.run()?;
        }
        Ok(())
    }
}
#[implement(IClassFactory)]
struct Factory;
impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> Result<()> {
        if iid.is_null() || out.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *out = std::ptr::null_mut();
        }
        if outer.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let engine: IActiveScript = Engine::new().into();
        let result = unsafe { engine.query(iid, out).ok() };
        if let Err(error) = &result {
            diagnostics::write(&format!(
                "stage=factory.create_interface failed: HRESULT=0x{:08X}",
                error.code().0
            ));
        }
        result
    }
    fn LockServer(&self, lock: BOOL) -> Result<()> {
        if lock.as_bool() {
            LOCKS.fetch_add(1, Ordering::SeqCst);
        } else {
            let _ = LOCKS.try_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_sub(1));
        }
        Ok(())
    }
}
/// Returns a class factory for the requested COM interface.
///
/// # Safety
/// Non-null class and interface IDs must point to readable GUIDs. A non-null
/// output pointer must reference writable storage for one interface pointer.
#[no_mangle]
pub unsafe extern "system" fn DllGetClassObject(
    clsid: *const GUID,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if clsid.is_null() || iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    *out = std::ptr::null_mut();
    if *clsid != CLSID && *clsid != PROBE_CLSID {
        diagnostics::write("stage=factory.resolve failed: unsupported class");
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    let factory: IClassFactory = Factory.into();
    let result = factory.query(iid, out);
    diagnostics::write(&format!("stage=factory.resolve result={result:?}"));
    result
}
// A host may keep factory references; never unload their live vtables.
#[no_mangle]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    HRESULT(1)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[implement(IActiveScriptSite)]
    struct TestSite;
    impl IActiveScriptSite_Impl for TestSite_Impl {
        fn GetLCID(&self) -> Result<u32> {
            Ok(0)
        }
        fn GetItemInfo(
            &self,
            _: &PCWSTR,
            _: u32,
            _: OutRef<IUnknown>,
            _: OutRef<ITypeInfo>,
        ) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn GetDocVersionString(&self) -> Result<BSTR> {
            Ok(BSTR::from("test"))
        }
        fn OnScriptTerminate(&self, _: *const VARIANT, _: *const EXCEPINFO) -> Result<()> {
            Ok(())
        }
        fn OnStateChange(&self, _: SCRIPTSTATE) -> Result<()> {
            Ok(())
        }
        fn OnScriptError(&self, _: Ref<IActiveScriptError>) -> Result<()> {
            Ok(())
        }
        fn OnEnterScript(&self) -> Result<()> {
            Ok(())
        }
        fn OnLeaveScript(&self) -> Result<()> {
            Ok(())
        }
    }
    #[test]
    fn factory_and_engine_lifecycle() {
        unsafe {
            let mut ptr = std::ptr::null_mut();
            assert_eq!(
                DllGetClassObject(&CLSID, &IClassFactory::IID, &mut ptr),
                HRESULT(0)
            );
            let factory = IClassFactory::from_raw(ptr);
            let engine: IActiveScript = factory.CreateInstance(None).unwrap();
            let parser: IActiveScriptParse64 = engine.cast().unwrap();
            parser.InitNew().unwrap();
            assert_eq!(engine.GetScriptState().unwrap(), SCRIPTSTATE_INITIALIZED);
            engine
                .InterruptScriptThread(0, std::ptr::null(), 0)
                .unwrap();
            engine.Close().unwrap();
            assert_eq!(engine.GetScriptState().unwrap(), SCRIPTSTATE_CLOSED);
        }
    }

    #[test]
    fn invalid_entry_is_reported_without_echoing_descriptor() {
        unsafe {
            let engine: IActiveScript = Engine::new().into();
            let parser: IActiveScriptParse64 = engine.cast().unwrap();
            parser.InitNew().unwrap();
            let site: IActiveScriptSite = TestSite.into();
            engine.SetScriptSite(&site).unwrap();
            let text = scb_core::w("{\"private_value\": SECRET_CONTENT}");
            parser
                .ParseScriptText(
                    PCWSTR(text.as_ptr()),
                    PCWSTR::null(),
                    None,
                    PCWSTR::null(),
                    0,
                    0,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
                .unwrap();
            let error = engine.SetScriptState(SCRIPTSTATE_STARTED).unwrap_err();
            assert_eq!(error.code(), E_FAIL);
            assert!(error.message().contains("Invalid bridge entry descriptor"));
            assert!(!error.message().contains("SECRET_CONTENT"));
            let log = diagnostics::read();
            assert!(log.contains("stage=entry.decode failed:"));
            assert!(!log.contains("SECRET_CONTENT"));
            let duplicate = parser
                .ParseScriptText(
                    PCWSTR(text.as_ptr()),
                    PCWSTR::null(),
                    None,
                    PCWSTR::null(),
                    0,
                    0,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
                .unwrap_err();
            assert!(duplicate.message().contains("Only one entry descriptor"));
            engine.Close().unwrap();
        }
    }

    #[test]
    fn host_can_obtain_global_dispatch_without_exporting_host_members() {
        unsafe {
            let engine: IActiveScript = Engine::new().into();
            let parser: IActiveScriptParse64 = engine.cast().unwrap();
            parser.InitNew().unwrap();
            let globals = engine.GetScriptDispatch(PCWSTR::null()).unwrap();
            let again = engine.GetScriptDispatch(w!("")).unwrap();
            assert_eq!(
                globals.cast::<IUnknown>().unwrap(),
                again.cast::<IUnknown>().unwrap()
            );
            assert_eq!(globals.GetTypeInfoCount().unwrap(), 0);
            assert_eq!(
                globals.GetTypeInfo(0, 0).err().unwrap().code(),
                windows::Win32::Foundation::DISP_E_BADINDEX
            );
            let names = [w!("Main"), w!("crt"), w!("Send")];
            let mut ids = [0; 3];
            assert_eq!(
                globals
                    .GetIDsOfNames(&GUID::zeroed(), names.as_ptr(), 3, 0, ids.as_mut_ptr())
                    .unwrap_err()
                    .code(),
                windows::Win32::Foundation::DISP_E_UNKNOWNNAME
            );
            assert_eq!(ids, [-1; 3]);
            assert_eq!(
                globals
                    .Invoke(
                        1,
                        &GUID::zeroed(),
                        0,
                        DISPATCH_METHOD,
                        &DISPPARAMS::default(),
                        None,
                        None,
                        None
                    )
                    .unwrap_err()
                    .code(),
                windows::Win32::Foundation::DISP_E_MEMBERNOTFOUND
            );
            assert_eq!(
                engine
                    .GetScriptDispatch(w!("unknown"))
                    .err()
                    .unwrap()
                    .code(),
                E_INVALIDARG
            );
            engine.Close().unwrap();
            // A host-held reference remains valid after the engine is released.
            drop(again);
            drop(parser);
            drop(engine);
            assert_eq!(globals.GetTypeInfoCount().unwrap(), 0);
        }
    }

    #[test]
    fn cleanup_cannot_turn_a_failure_into_cancellation() {
        let trace = diagnostics::Trace::new();
        let stop = AtomicBool::new(false);
        let failure = terminal::finish_run(
            Err(anyhow::anyhow!("Connected failed")),
            &stop,
            || Ok(true),
            &trace,
        );
        stop.store(true, Ordering::Relaxed);
        assert_eq!(
            finish_terminal_run(failure, &trace).unwrap_err().code(),
            E_FAIL
        );
        assert!(finish_terminal_run(Ok(()), &trace).is_ok());
    }

    #[test]
    fn diagnostics_exclude_untrusted_error_text_on_failure_and_cancellation() {
        let trace = diagnostics::Trace::new();
        let secret = "PRIVATE_ERROR_FIXTURE";
        for cancelled in [true, false] {
            let error =
                anyhow::Error::new(std::io::Error::new(std::io::ErrorKind::NotFound, secret))
                    .context(format!("Read {secret}"));
            let outcome =
                terminal::finish_run(Err(error), &AtomicBool::new(cancelled), || Ok(true), &trace);
            let result = finish_terminal_run(outcome, &trace);
            assert_eq!(result.is_ok(), cancelled);
        }
        let _: Result<()> = trace.checked("test.com", Err(Error::new(E_FAIL, secret)));
        let log = diagnostics::read();
        assert!(!log.contains(secret));
        assert!(log.contains("I/O NotFound"));
        assert!(log.contains("stage=test.com failed: HRESULT=0x80004005"));
    }
}

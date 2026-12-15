use anyhow::Result;
use windows::{
    core::{GUID, PCWSTR},
    Win32::System::{Com::*, Variant::VARIANT},
};
#[derive(Clone)]
pub struct Dispatch(pub IDispatch);

// Only code-defined member names and numeric codes are suitable for reports.
// Both IErrorInfo and EXCEPINFO may include script text or local paths.
#[derive(Debug)]
pub(crate) struct CallFailure {
    member: &'static str,
    hresult: u32,
    scode: i32,
    wcode: u16,
}
impl std::fmt::Display for CallFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "SecureCRT {} HRESULT=0x{:08X} scode=0x{:08X} wCode={}",
            self.member, self.hresult, self.scode, self.wcode
        )
    }
}
impl std::error::Error for CallFailure {}

impl Dispatch {
    fn invoke(
        &self,
        name: &'static str,
        mut args: Vec<VARIANT>,
        flags: DISPATCH_FLAGS,
    ) -> Result<VARIANT> {
        let name_w = scb_core::w(name);
        let mut id = 0;
        let mut result = VARIANT::default();
        let mut exception = ExceptionInfo::default();
        unsafe {
            self.0
                .GetIDsOfNames(&GUID::zeroed(), &PCWSTR(name_w.as_ptr()), 1, 0, &mut id)
        }
        .map_err(|e| exception.failure(name, e))?;
        args.reverse();
        let mut named = -3i32;
        let params = DISPPARAMS {
            rgvarg: args.as_mut_ptr(),
            cArgs: args.len() as u32,
            rgdispidNamedArgs: if flags == DISPATCH_PROPERTYPUT {
                &mut named
            } else {
                std::ptr::null_mut()
            },
            cNamedArgs: if flags == DISPATCH_PROPERTYPUT { 1 } else { 0 },
        };
        unsafe {
            self.0.Invoke(
                id,
                &GUID::zeroed(),
                0,
                flags,
                &params,
                Some(&mut result),
                Some(&mut exception.0),
                None,
            )
        }
        .map_err(|e| exception.failure(name, e))?;
        Ok(result)
    }
    pub fn get(&self, name: &'static str) -> Result<VARIANT> {
        self.invoke(name, vec![], DISPATCH_PROPERTYGET)
    }
    pub fn set(&self, name: &'static str, value: impl Into<VARIANT>) -> Result<()> {
        self.invoke(name, vec![value.into()], DISPATCH_PROPERTYPUT)?;
        Ok(())
    }
    pub fn call(&self, name: &'static str, args: Vec<VARIANT>) -> Result<VARIANT> {
        self.invoke(name, args, DISPATCH_METHOD)
    }
    pub fn obj(&self, name: &'static str) -> Result<Self> {
        Ok(Self(IDispatch::try_from(&self.get(name)?)?))
    }
    pub fn object_call(&self, name: &'static str, args: Vec<VARIANT>) -> Result<Self> {
        Ok(Self(IDispatch::try_from(&self.call(name, args)?)?))
    }
    pub fn text(&self, name: &'static str) -> Result<String> {
        string(&self.get(name)?)
    }
    pub fn int(&self, name: &'static str) -> Result<i32> {
        Ok(i32::try_from(&self.get(name)?)?)
    }
    pub fn boolean(&self, name: &'static str) -> Result<bool> {
        Ok(bool::try_from(&self.get(name)?)?)
    }
}

// EXCEPINFO's BSTR fields are ManuallyDrop in windows-rs. Own and release them
// even on error; some hosts provide the description via deferred fill-in.
#[derive(Default)]
pub(crate) struct ExceptionInfo(pub EXCEPINFO);
impl ExceptionInfo {
    pub(crate) fn failure(
        &mut self,
        member: &'static str,
        error: windows::core::Error,
    ) -> CallFailure {
        if let Some(fill) = self.0.pfnDeferredFillIn.take() {
            let _ = unsafe { fill(&mut self.0) };
        }
        CallFailure {
            member,
            hresult: error.code().0 as u32,
            scode: self.0.scode,
            wcode: self.0.wCode,
        }
    }
}
impl Drop for ExceptionInfo {
    fn drop(&mut self) {
        unsafe {
            std::mem::ManuallyDrop::drop(&mut self.0.bstrSource);
            std::mem::ManuallyDrop::drop(&mut self.0.bstrDescription);
            std::mem::ManuallyDrop::drop(&mut self.0.bstrHelpFile);
        }
    }
}
pub fn string(v: &VARIANT) -> Result<String> {
    if v.vt() != windows::Win32::System::Variant::VT_BSTR {
        anyhow::bail!("Expected terminal string");
    }
    Ok(unsafe { v.Anonymous.Anonymous.Anonymous.bstrVal.to_string() })
}

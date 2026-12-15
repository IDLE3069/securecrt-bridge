//! The bridge descriptor exports no script globals. Hosts may still request a
//! valid global IDispatch while loading or releasing the resident script.
use windows::{
    core::*,
    Win32::{
        Foundation::{
            DISP_E_BADINDEX, DISP_E_MEMBERNOTFOUND, DISP_E_UNKNOWNINTERFACE, DISP_E_UNKNOWNNAME,
            E_POINTER,
        },
        System::{Com::*, Variant::VARIANT},
    },
};

#[implement(IDispatch)]
pub struct ScriptGlobals;

impl IDispatch_Impl for ScriptGlobals_Impl {
    fn GetTypeInfoCount(&self) -> Result<u32> {
        Ok(0)
    }
    fn GetTypeInfo(&self, _: u32, _: u32) -> Result<ITypeInfo> {
        Err(DISP_E_BADINDEX.into())
    }
    fn GetIDsOfNames(
        &self,
        iid: *const GUID,
        names: *const PCWSTR,
        count: u32,
        _: u32,
        ids: *mut i32,
    ) -> Result<()> {
        if iid.is_null() || (count != 0 && (ids.is_null() || names.is_null())) {
            return Err(E_POINTER.into());
        }
        if unsafe { *iid } != GUID::zeroed() {
            return Err(DISP_E_UNKNOWNINTERFACE.into());
        }
        for index in 0..count as usize {
            unsafe {
                *ids.add(index) = -1;
            }
        }
        if count == 0 {
            Ok(())
        } else {
            Err(DISP_E_UNKNOWNNAME.into())
        }
    }
    fn Invoke(
        &self,
        _: i32,
        iid: *const GUID,
        _: u32,
        _: DISPATCH_FLAGS,
        _: *const DISPPARAMS,
        _: *mut VARIANT,
        _: *mut EXCEPINFO,
        _: *mut u32,
    ) -> Result<()> {
        if iid.is_null() {
            return Err(E_POINTER.into());
        }
        if unsafe { *iid } != GUID::zeroed() {
            return Err(DISP_E_UNKNOWNINTERFACE.into());
        }
        Err(DISP_E_MEMBERNOTFOUND.into())
    }
}

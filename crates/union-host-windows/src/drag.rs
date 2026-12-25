//! Native OLE data and continuation adapters, with no system clipboard access.
#[path = "drag/authority.rs"]
mod authority;
use authority::Authority;
pub(crate) use authority::{LaneDrop, Target};

use std::{
    cell::RefCell,
    mem::ManuallyDrop,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
};

use crate::file_drop;
use windows::Win32::{
    Foundation::*,
    System::{
        Com::*,
        Memory::*,
        Ole::*,
        SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS},
    },
};
use windows_core::{BOOL, HRESULT, Owned, Ref, Result, implement};

const CONTINUE: u8 = 0;
const COMMIT: u8 = 1;
const CANCEL: u8 = 2;

#[derive(Clone)]
pub(crate) struct Intent(Arc<AtomicU8>);

impl Intent {
    pub(crate) fn new() -> Self {
        Self(Arc::new(AtomicU8::new(CONTINUE)))
    }

    pub(crate) fn commit(&self) -> bool {
        self.0
            .compare_exchange(CONTINUE, COMMIT, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub(crate) fn cancel(&self) {
        self.0.store(CANCEL, Ordering::Release);
    }

    fn status(&self) -> u8 {
        self.0.load(Ordering::Acquire)
    }
}

pub(crate) fn format() -> FORMATETC {
    FORMATETC {
        cfFormat: CF_HDROP.0 as u16,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
        ..FORMATETC::default()
    }
}

fn query(request: *const FORMATETC) -> HRESULT {
    // SAFETY: COM callers supply a readable FORMATETC for this callback.
    let Some(request) = (unsafe { request.as_ref() }) else {
        return E_POINTER;
    };
    if request.cfFormat != CF_HDROP.0 as u16 {
        DV_E_CLIPFORMAT
    } else if request.dwAspect != DVASPECT_CONTENT.0 {
        DV_E_DVASPECT
    } else if request.lindex != -1 {
        DV_E_LINDEX
    } else if !request.ptd.is_null() {
        DV_E_DVTARGETDEVICE
    } else if request.tymed & TYMED_HGLOBAL.0 as u32 == 0 {
        DV_E_TYMED
    } else {
        S_OK
    }
}

#[implement(IEnumFORMATETC)]
struct Formats(AtomicBool);

impl IEnumFORMATETC_Impl for Formats_Impl {
    fn Next(&self, count: u32, result: *mut FORMATETC, fetched: *mut u32) -> HRESULT {
        if count == 0 {
            return S_OK;
        }
        if result.is_null() || (fetched.is_null() && count != 1) {
            return E_POINTER;
        }
        let pending = !self.0.swap(true, Ordering::Relaxed);
        // SAFETY: COM caller supplied at least count writable slots. At most one is filled.
        unsafe {
            if pending {
                result.write(format());
            }
            if !fetched.is_null() {
                fetched.write(u32::from(pending));
            }
        }
        if pending && count == 1 { S_OK } else { S_FALSE }
    }

    fn Skip(&self, count: u32) -> Result<()> {
        if count == 0 || (!self.0.swap(true, Ordering::Relaxed) && count == 1) {
            Ok(())
        } else {
            // Return the positive HRESULT for a short enumeration through the generated thunk.
            Err(S_FALSE.into())
        }
    }

    fn Reset(&self) -> Result<()> {
        self.0.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn Clone(&self) -> Result<IEnumFORMATETC> {
        Ok(Formats(AtomicBool::new(self.0.load(Ordering::Relaxed))).into())
    }
}

#[implement(IDataObject)]
struct DragData {
    payload: Vec<u8>,
    intent: Intent,
    authority: Option<Rc<Authority>>,
}

impl IDataObject_Impl for DragData_Impl {
    fn QueryGetData(&self, request: *const FORMATETC) -> HRESULT {
        if self.intent.status() == CANCEL
            || self.authority.as_ref().is_some_and(|gate| !gate.live())
        {
            E_FAIL
        } else {
            query(request)
        }
    }

    fn GetData(&self, request: *const FORMATETC) -> Result<STGMEDIUM> {
        self.QueryGetData(request).ok()?;
        if self.authority.is_some() && self.intent.status() != COMMIT {
            return Err(E_FAIL.into());
        }
        // SAFETY: fresh movable HGLOBAL owned until the successful STGMEDIUM return.
        let storage = unsafe { Owned::new(GlobalAlloc(GHND, self.payload.len())?) };
        // SAFETY: valid unlocked storage; the pointer remains valid until GlobalUnlock.
        let ptr = unsafe { GlobalLock(*storage) }.cast::<u8>();
        if ptr.is_null() {
            return Err(windows_core::Error::from_win32());
        }
        // SAFETY: source and destination are disjoint and the destination has the allocated length.
        unsafe {
            ptr.copy_from_nonoverlapping(self.payload.as_ptr(), self.payload.len());
            let _ = GlobalUnlock(*storage);
        }
        self.QueryGetData(request).ok()?;
        let h_global = *storage;
        std::mem::forget(storage);
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: h_global },
            pUnkForRelease: ManuallyDrop::new(None),
        })
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(DV_E_FORMATETC.into())
    }
    fn GetCanonicalFormatEtc(&self, input: *const FORMATETC, output: *mut FORMATETC) -> HRESULT {
        if output.is_null() {
            return E_POINTER;
        }
        // SAFETY: the COM caller owns one initialized output slot.
        unsafe {
            output.write(FORMATETC::default());
        }
        let found = self.QueryGetData(input);
        if found == S_OK {
            DATA_S_SAMEFORMATETC
        } else {
            found
        }
    }
    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        Ok(Formats(AtomicBool::new(false)).into())
    }
    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<'_, IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

fn encode_roots(roots: &[PathBuf]) -> Option<Vec<u8>> {
    let roots = roots
        .iter()
        .map(|p| p.to_str())
        .collect::<Option<Vec<_>>>()?;
    file_drop::encode(roots.into_iter())
}

pub(crate) fn data(roots: &[PathBuf], intent: &Intent) -> Option<IDataObject> {
    let payload = encode_roots(roots)?;
    Some(
        DragData {
            payload,
            intent: intent.clone(),
            authority: None,
        }
        .into(),
    )
}

struct Medium(STGMEDIUM);
impl Drop for Medium {
    fn drop(&mut self) {
        // SAFETY: exactly one ReleaseStgMedium for a successful GetData result.
        unsafe { ReleaseStgMedium(&mut self.0) }
    }
}

pub(crate) fn paths(data: &IDataObject) -> Option<Vec<PathBuf>> {
    // SAFETY: called on the drop target's owning apartment; the descriptor is initialized.
    let medium = Medium(unsafe { data.GetData(&format()).ok()? });
    if medium.0.tymed != TYMED_HGLOBAL.0 as u32 {
        return None;
    }
    // SAFETY: the union is discriminated by TYMED_HGLOBAL; medium lives past the unlock.
    let h = unsafe { medium.0.u.hGlobal };
    // SAFETY: a valid GlobalAlloc handle was supplied by this OLE medium.
    let len = unsafe { GlobalSize(h) };
    if len == 0 || len > file_drop::MAX_DROP_BYTES {
        return None;
    }
    // SAFETY: read the bounded medium only during the GlobalLock loan.
    let ptr = unsafe { GlobalLock(h) }.cast::<u8>();
    if ptr.is_null() {
        return None;
    }
    // SAFETY: GlobalSize reports the extent of the locked allocation.
    let paths = file_drop::decode(unsafe { std::slice::from_raw_parts(ptr, len) });
    // SAFETY: balance this thread's lock before the medium releases the allocation.
    let _ = unsafe { GlobalUnlock(h) };
    Some(paths?.into_iter().map(PathBuf::from).collect())
}

#[implement(IDropSource)]
struct DropSource {
    intent: Intent,
    authority: Option<Rc<Authority>>,
}
impl IDropSource_Impl for DropSource_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if let Some(gate) = &self.authority {
            return gate.query(escape.as_bool(), keys);
        }
        // Physical button state, including generic release-all, never authorizes
        // a drop. Only the authenticated original gesture can request commit.
        if escape.as_bool() {
            self.intent.cancel();
        }
        match self.intent.status() {
            CANCEL => DRAGDROP_S_CANCEL,
            COMMIT => DRAGDROP_S_DROP,
            _ => S_OK,
        }
    }
    fn GiveFeedback(&self, effect: DROPEFFECT) -> HRESULT {
        if let Some(gate) = &self.authority {
            gate.feedback(effect);
        }
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

pub(crate) fn source(intent: &Intent) -> IDropSource {
    DropSource {
        intent: intent.clone(),
        authority: None,
    }
    .into()
}

/// The portal is preparatory only. In particular a generic mouse-up cannot
/// commit a local Explorer drop there. OLE owns all real target callbacks.
#[derive(Default)]
pub(crate) enum Portal {
    #[default]
    Idle,
    Armed,
    Reading(Rc<()>),
    Offered(Vec<PathBuf>),
    Observed,
}

impl Portal {
    pub(crate) fn arm(&mut self) {
        *self = Self::Armed;
    }

    pub(crate) fn take(&mut self) -> Option<Vec<PathBuf>> {
        if matches!(self, Self::Offered(_))
            && let Self::Offered(paths) = std::mem::replace(self, Self::Observed)
        {
            Some(paths)
        } else {
            None
        }
    }
}

#[implement(IDropTarget)]
struct DropTarget(Rc<RefCell<Portal>>);

fn refuse(effect: *mut DROPEFFECT) -> Result<DROPEFFECT> {
    // SAFETY: I/O parameter is a writable slot lent by OLE for this callback.
    let effect = unsafe { effect.as_mut() }.ok_or(E_POINTER)?;
    Ok(std::mem::replace(effect, DROPEFFECT_NONE))
}

impl IDropTarget_Impl for DropTarget_Impl {
    fn DragEnter(
        &self,
        data: Ref<'_, IDataObject>,
        keys: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        let requested = refuse(effect)?;
        let Ok(mut portal) = self.0.try_borrow_mut() else {
            return Ok(());
        };
        if !matches!(*portal, Portal::Armed)
            || requested.0 & DROPEFFECT_COPY.0 == 0
            || keys.0 != MK_LBUTTON.0
        {
            *portal = Portal::Idle;
            return Ok(());
        }
        let token = Rc::new(());
        *portal = Portal::Reading(token.clone());
        // No RefCell borrow across COM calls: a foreign data provider can pump
        // messages. Leave, release or rearm invalidates the pending sample.
        drop(portal);
        let selection = data.as_ref().and_then(paths);
        if let Ok(mut portal) = self.0.try_borrow_mut()
            && matches!(&*portal, Portal::Reading(active) if Rc::ptr_eq(active, &token))
        {
            *portal = selection.map_or(Portal::Idle, Portal::Offered);
        }
        Ok(())
    }

    fn DragOver(
        &self,
        keys: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        refuse(effect)?;
        if keys.0 != MK_LBUTTON.0 {
            self.DragLeave()?;
        }
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        if let Ok(mut portal) = self.0.try_borrow_mut() {
            *portal = Portal::Idle;
        }
        Ok(())
    }

    fn Drop(
        &self,
        _: Ref<'_, IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        let result = refuse(effect).map(drop);
        self.DragLeave()?;
        result
    }
}

pub(crate) fn target(portal: &Rc<RefCell<Portal>>) -> IDropTarget {
    DropTarget(portal.clone()).into()
}

/// OLE needs an STA, not just CoInitializeEx. Neither apartment nor a
/// registration can move to another thread.
pub(crate) struct OleSta(std::marker::PhantomData<Rc<()>>);

impl OleSta {
    pub(crate) fn enter() -> Result<Self> {
        // SAFETY: initializes this thread only; Drop balances the success.
        unsafe {
            OleInitialize(None)?;
        }
        Ok(Self(std::marker::PhantomData))
    }

    /// # Safety
    /// `window` is owned by this STA and must remain alive through revocation.
    /// A visible portal's thread must continue to dispatch window messages.
    pub(crate) unsafe fn register(
        &self,
        window: HWND,
        target: &IDropTarget,
    ) -> Result<Registration<'_>> {
        // SAFETY: the caller keeps the STA's window live until the guard drops.
        unsafe {
            RegisterDragDrop(window, target)?;
        }
        Ok(Registration {
            window,
            _apartment: self,
        })
    }
}

impl Drop for OleSta {
    fn drop(&mut self) {
        // SAFETY: balances OleInitialize on the same thread, after revocation.
        unsafe { OleUninitialize() }
    }
}

pub(crate) struct Registration<'a> {
    window: HWND,
    _apartment: &'a OleSta,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        // SAFETY: still on the same STA with its owned window alive.
        let _ = unsafe { RevokeDragDrop(self.window) };
    }
}

//! Windows OLE outbound file drag-and-drop (`DoDragDrop`).
//!
//! Supports two modes:
//! 1. **Local on-disk files** (`CF_HDROP` via `DROPFILES`): zero-copy native
//!    copy drag to Explorer / Desktop / any drop-accepting Win32 app.
//! 2. **Remote / virtual SFTP files** (`CFSTR_FILEDESCRIPTORW` +
//!    `CFSTR_FILECONTENTS` `IStream` + `IDataObjectAsyncCapability`):
//!    Windows Explorer accepts the drop asynchronously, returns immediately
//!    from `DoDragDrop` without freezing our UI thread, and reads each file's
//!    `IStream` on its own background copy thread with native Windows copy
//!    progress UI.

use std::ffi::c_void;
use std::io::Read;
use std::mem::{ManuallyDrop, size_of};
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result};
use windows::Win32::Foundation::{
    DV_E_FORMATETC, DV_E_LINDEX, DV_E_TYMED, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER,
    FILETIME, HGLOBAL, S_FALSE, S_OK,
};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::{
    CoTaskMemAlloc, DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IBindCtx, IDataObject,
    IDataObject_Impl, IEnumFORMATETC, IEnumFORMATETC_Impl, IEnumSTATDATA, ISequentialStream,
    ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE, STATFLAG, STATFLAG_NONAME, STATSTG,
    STGC, STGMEDIUM, STGMEDIUM_0, STGTY_STREAM, STREAM_SEEK, STREAM_SEEK_CUR, STREAM_SEEK_END,
    STREAM_SEEK_SET, TYMED_HGLOBAL, TYMED_ISTREAM,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{
    CF_HDROP, DoDragDrop, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropSource,
    IDropSource_Impl, OleInitialize,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MK_RBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows::Win32::UI::Shell::{
    CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, CFSTR_PREFERREDDROPEFFECT, DROPFILES,
    FD_ATTRIBUTES, FD_FILESIZE, FD_WRITESTIME, FILEDESCRIPTORW, IDataObjectAsyncCapability,
    IDataObjectAsyncCapability_Impl,
};
use windows_core::{BOOL, Error as WinError, HRESULT, PWSTR, Ref, implement};

use crate::{
    DragOutcome, LocalDragFile, VirtualDragEntry, VirtualStreamFactory, sanitize_relative_path,
    unix_secs_to_filetime_u64,
};

// Standard OLE drag-drop status HRESULTs (defined in winerror.h).
const DRAGDROP_S_DROP: HRESULT = HRESULT(0x0004_0100u32 as i32);
const DRAGDROP_S_CANCEL: HRESULT = HRESULT(0x0004_0101u32 as i32);
const DRAGDROP_S_USEDEFAULTCURSORS: HRESULT = HRESULT(0x0004_0102u32 as i32);
const OLE_E_ADVISENOTSUPPORTED: HRESULT = HRESULT(0x8004_0003u32 as i32);
const DATA_S_SAMEFORMATETC: HRESULT = HRESULT(0x0004_0130u32 as i32);
const STG_E_INVALIDFUNCTION: HRESULT = HRESULT(0x8003_0001u32 as i32);
const STG_E_READFAULT: HRESULT = HRESULT(0x8003_001Eu32 as i32);
/// `HRESULT_FROM_WIN32(ERROR_CANCELLED)` (`1223`): tells Windows Explorer's
/// `IFileOperation` copy engine that the user cancelled the transfer, so Shell
/// cleans up any partial destination file silently with no error dialog.
const HRESULT_ERROR_CANCELLED: HRESULT = HRESULT(0x8007_04C7u32 as i32);

/// Clipboard format IDs lazily registered once per process.
#[derive(Clone, Copy)]
struct DragFormats {
    file_descriptor_w: u16,
    file_contents: u16,
    preferred_drop_effect: u16,
}

fn drag_formats() -> DragFormats {
    static FORMATS: std::sync::OnceLock<DragFormats> = std::sync::OnceLock::new();
    *FORMATS.get_or_init(|| unsafe {
        DragFormats {
            file_descriptor_w: RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW) as u16,
            file_contents: RegisterClipboardFormatW(CFSTR_FILECONTENTS) as u16,
            preferred_drop_effect: RegisterClipboardFormatW(CFSTR_PREFERREDDROPEFFECT) as u16,
        }
    })
}

/// Ensure OLE is initialized on the calling thread (`gpui_platform_windows`
/// already calls `OleInitialize` on the main STA thread, so this is a cheap
/// no-op / refcount bump there, and keeps standalone tests working).
fn ensure_ole_initialized() {
    let _ = unsafe { OleInitialize(None) };
}

pub(crate) fn start_local_file_drag(files: &[LocalDragFile]) -> Result<DragOutcome> {
    ensure_ole_initialized();
    let hdrop_bytes = build_hdrop_bytes(files);
    if hdrop_bytes.is_empty() {
        return Ok(DragOutcome::Cancelled);
    }

    let data_object: IDataObject = LocalFilesDataObject {
        formats: drag_formats(),
        hdrop_bytes,
    }
    .into();
    let drop_source: IDropSource = SimpleDropSource.into();

    run_ole_drag(&data_object, &drop_source, None)
}

pub(crate) fn start_virtual_file_drag(
    entries: Vec<VirtualDragEntry>,
    open_stream: VirtualStreamFactory,
) -> Result<DragOutcome> {
    ensure_ole_initialized();
    let sanitized: Vec<VirtualDragEntry> = entries
        .into_iter()
        .filter_map(|mut entry| {
            let clean = sanitize_relative_path(&entry.relative_path);
            if clean.is_empty() {
                return None;
            }
            entry.relative_path = clean;
            Some(entry)
        })
        .collect();
    if sanitized.is_empty() {
        return Ok(DragOutcome::Cancelled);
    }

    let async_started = Arc::new(AtomicBool::new(false));
    let data_object: IDataObject = VirtualFilesDataObject {
        formats: drag_formats(),
        entries: sanitized,
        open_stream,
        async_mode: AtomicBool::new(true),
        in_operation: AtomicBool::new(false),
        async_started: async_started.clone(),
    }
    .into();
    let drop_source: IDropSource = SimpleDropSource.into();

    run_ole_drag(&data_object, &drop_source, Some(&async_started))
}

static OUTBOUND_DRAG_ACTIVE: AtomicBool = AtomicBool::new(false);

pub(crate) fn is_external_drag_active() -> bool {
    OUTBOUND_DRAG_ACTIVE.load(Ordering::Acquire)
}

struct OutboundDragGuard;

impl OutboundDragGuard {
    fn enter() -> Self {
        OUTBOUND_DRAG_ACTIVE.store(true, Ordering::Release);
        Self
    }
}

impl Drop for OutboundDragGuard {
    fn drop(&mut self) {
        OUTBOUND_DRAG_ACTIVE.store(false, Ordering::Release);
    }
}

fn run_ole_drag(
    data_object: &IDataObject,
    drop_source: &IDropSource,
    async_started: Option<&AtomicBool>,
) -> Result<DragOutcome> {
    let _guard = OutboundDragGuard::enter();

    // Release GPUI's `WM_LBUTTONDOWN` mouse capture so OLE's modal drag loop
    // owns pointer input cleanly.
    let _ = unsafe { ReleaseCapture() };

    let mut effect = DROPEFFECT_NONE;
    let hr = unsafe { DoDragDrop(data_object, drop_source, DROPEFFECT_COPY, &mut effect) };
    let started_async = async_started
        .map(|flag| flag.load(Ordering::Acquire))
        .unwrap_or(false);

    if hr == DRAGDROP_S_DROP && (effect != DROPEFFECT_NONE || started_async) {
        Ok(DragOutcome::Dropped)
    } else if hr == DRAGDROP_S_CANCEL || hr == DRAGDROP_S_DROP {
        Ok(DragOutcome::Cancelled)
    } else {
        Err(WinError::from(hr)).context("Win32 DoDragDrop failed")
    }
}

// ---------------------------------------------------------------------------
// HGLOBAL serialization helpers
// ---------------------------------------------------------------------------

fn alloc_hglobal_bytes(bytes: &[u8]) -> windows_core::Result<HGLOBAL> {
    unsafe {
        let hglobal = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len())
            .map_err(|_| WinError::from(E_OUTOFMEMORY))?;
        let ptr = GlobalLock(hglobal);
        if ptr.is_null() {
            return Err(WinError::from(E_OUTOFMEMORY));
        }
        ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
        let _ = GlobalUnlock(hglobal);
        Ok(hglobal)
    }
}

fn hglobal_medium(bytes: &[u8]) -> windows_core::Result<STGMEDIUM> {
    let hglobal = alloc_hglobal_bytes(bytes)?;
    Ok(STGMEDIUM {
        tymed: TYMED_HGLOBAL.0 as u32,
        u: STGMEDIUM_0 { hGlobal: hglobal },
        pUnkForRelease: ManuallyDrop::new(None),
    })
}

fn preferred_copy_medium() -> windows_core::Result<STGMEDIUM> {
    hglobal_medium(&DROPEFFECT_COPY.0.to_le_bytes())
}

/// Serialize a Win32 `DROPFILES` struct + double-null-terminated UTF-16LE path
/// list for `CF_HDROP`.
pub(crate) fn build_hdrop_bytes(files: &[LocalDragFile]) -> Vec<u8> {
    let mut wide_paths: Vec<u16> = Vec::new();
    for file in files {
        let mut units: Vec<u16> = file.path.as_os_str().encode_wide().collect();
        if units.is_empty() {
            continue;
        }
        wide_paths.append(&mut units);
        wide_paths.push(0);
    }
    if wide_paths.is_empty() {
        return Vec::new();
    }
    wide_paths.push(0); // final double-null terminator

    let header_size = size_of::<DROPFILES>();
    let mut out = vec![0u8; header_size + wide_paths.len() * size_of::<u16>()];
    let header = DROPFILES {
        pFiles: header_size as u32,
        pt: Default::default(),
        fNC: BOOL(0),
        fWide: BOOL(1),
    };
    unsafe {
        ptr::write_unaligned(out.as_mut_ptr() as *mut DROPFILES, header);
        ptr::copy_nonoverlapping(
            wide_paths.as_ptr() as *const u8,
            out.as_mut_ptr().add(header_size),
            wide_paths.len() * size_of::<u16>(),
        );
    }
    out
}

/// Serialize a Win32 `FILEGROUPDESCRIPTORW` (`cItems` + `N * FILEDESCRIPTORW`)
/// for `CFSTR_FILEDESCRIPTORW`.
pub(crate) fn build_file_group_descriptor_w(entries: &[VirtualDragEntry]) -> Vec<u8> {
    let count = entries.len();
    let desc_size = size_of::<FILEDESCRIPTORW>();
    let total = size_of::<u32>() + count * desc_size;
    let mut out = vec![0u8; total];

    let count_bytes = (count as u32).to_le_bytes();
    out[..4].copy_from_slice(&count_bytes);

    for (idx, entry) in entries.iter().enumerate() {
        let mut desc = FILEDESCRIPTORW::default();
        // Deliberately omit `FD_PROGRESSUI` so Windows Explorer does not pop up
        // its own native file-copy progress dialog — CrabPort renders transfer
        // progress natively in its own TransferCenter / toolbar.
        let mut flags = FD_ATTRIBUTES.0 as u32;
        desc.dwFileAttributes = if entry.is_dir {
            FILE_ATTRIBUTE_DIRECTORY.0
        } else {
            FILE_ATTRIBUTE_NORMAL.0
        };
        if let Some(sz) = entry.size
            && !entry.is_dir
        {
            flags |= FD_FILESIZE.0 as u32;
            desc.nFileSizeHigh = (sz >> 32) as u32;
            desc.nFileSizeLow = (sz & 0xFFFF_FFFF) as u32;
        }
        if let Some(unix_secs) = entry.modified_secs
            && let Some(ft) = unix_secs_to_filetime_u64(unix_secs)
        {
            flags |= FD_WRITESTIME.0 as u32;
            desc.ftLastWriteTime = FILETIME {
                dwLowDateTime: (ft & 0xFFFF_FFFF) as u32,
                dwHighDateTime: (ft >> 32) as u32,
            };
        }
        desc.dwFlags = flags;

        let wide: Vec<u16> = entry.relative_path.encode_utf16().take(259).collect();
        for (i, ch) in wide.into_iter().enumerate() {
            desc.cFileName[i] = ch;
        }

        unsafe {
            let dst = out.as_mut_ptr().add(size_of::<u32>() + idx * desc_size);
            ptr::write_unaligned(dst as *mut FILEDESCRIPTORW, desc);
        }
    }

    out
}

fn format_etc(cf: u16, tymed: u32, lindex: i32) -> FORMATETC {
    FORMATETC {
        cfFormat: cf,
        ptd: ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex,
        tymed,
    }
}

// ---------------------------------------------------------------------------
// IDropSource
// ---------------------------------------------------------------------------

#[implement(IDropSource)]
struct SimpleDropSource;

impl IDropSource_Impl for SimpleDropSource_Impl {
    fn QueryContinueDrag(&self, fescapepressed: BOOL, grfkeystate: MODIFIERKEYS_FLAGS) -> HRESULT {
        if fescapepressed.as_bool() || (grfkeystate.0 & MK_RBUTTON.0) != 0 {
            return DRAGDROP_S_CANCEL;
        }
        if (grfkeystate.0 & MK_LBUTTON.0) == 0 {
            return DRAGDROP_S_DROP;
        }
        S_OK
    }

    fn GiveFeedback(&self, _dweffect: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

// ---------------------------------------------------------------------------
// IEnumFORMATETC
// ---------------------------------------------------------------------------

#[implement(IEnumFORMATETC)]
struct FormatEnumerator {
    formats: Vec<FORMATETC>,
    index: AtomicUsize,
}

impl IEnumFORMATETC_Impl for FormatEnumerator_Impl {
    fn Next(&self, celt: u32, rgelt: *mut FORMATETC, pceltfetched: *mut u32) -> HRESULT {
        if rgelt.is_null() {
            return E_POINTER;
        }
        if celt > 1 && pceltfetched.is_null() {
            return E_INVALIDARG;
        }
        let mut fetched = 0u32;
        while fetched < celt {
            let idx = self.index.load(Ordering::Relaxed);
            if idx >= self.formats.len() {
                break;
            }
            if self
                .index
                .compare_exchange(idx, idx + 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                unsafe {
                    rgelt.add(fetched as usize).write(self.formats[idx]);
                }
                fetched += 1;
            }
        }
        if !pceltfetched.is_null() {
            unsafe { *pceltfetched = fetched };
        }
        if fetched == celt { S_OK } else { S_FALSE }
    }

    fn Skip(&self, celt: u32) -> windows_core::Result<()> {
        let cur = self.index.load(Ordering::Acquire);
        let next = cur.saturating_add(celt as usize);
        if next <= self.formats.len() {
            self.index.store(next, Ordering::Release);
            Ok(())
        } else {
            self.index.store(self.formats.len(), Ordering::Release);
            Err(WinError::from(S_FALSE))
        }
    }

    fn Reset(&self) -> windows_core::Result<()> {
        self.index.store(0, Ordering::Release);
        Ok(())
    }

    fn Clone(&self) -> windows_core::Result<IEnumFORMATETC> {
        let cloned: IEnumFORMATETC = FormatEnumerator {
            formats: self.formats.clone(),
            index: AtomicUsize::new(self.index.load(Ordering::Acquire)),
        }
        .into();
        Ok(cloned)
    }
}

// ---------------------------------------------------------------------------
// LocalFilesDataObject (CF_HDROP)
// ---------------------------------------------------------------------------

#[implement(IDataObject)]
struct LocalFilesDataObject {
    formats: DragFormats,
    hdrop_bytes: Vec<u8>,
}

impl LocalFilesDataObject {
    fn match_format(&self, fmt: &FORMATETC) -> Result<u16, HRESULT> {
        if fmt.dwAspect != DVASPECT_CONTENT.0 {
            return Err(DV_E_FORMATETC);
        }
        if fmt.cfFormat == CF_HDROP.0 {
            if (fmt.tymed & TYMED_HGLOBAL.0 as u32) == 0 {
                return Err(DV_E_TYMED);
            }
            if fmt.lindex != -1 {
                return Err(DV_E_LINDEX);
            }
            return Ok(CF_HDROP.0);
        }
        if fmt.cfFormat == self.formats.preferred_drop_effect {
            if (fmt.tymed & TYMED_HGLOBAL.0 as u32) == 0 {
                return Err(DV_E_TYMED);
            }
            if fmt.lindex != -1 {
                return Err(DV_E_LINDEX);
            }
            return Ok(self.formats.preferred_drop_effect);
        }
        Err(DV_E_FORMATETC)
    }
}

impl IDataObject_Impl for LocalFilesDataObject_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> windows_core::Result<STGMEDIUM> {
        let fmt = unsafe { pformatetcin.as_ref() }.ok_or_else(|| WinError::from(E_INVALIDARG))?;
        match self.match_format(fmt).map_err(WinError::from)? {
            cf if cf == CF_HDROP.0 => hglobal_medium(&self.hdrop_bytes),
            _ => preferred_copy_medium(),
        }
    }

    fn GetDataHere(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *mut STGMEDIUM,
    ) -> windows_core::Result<()> {
        Err(WinError::from(E_NOTIMPL))
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        let Some(fmt) = (unsafe { pformatetc.as_ref() }) else {
            return E_INVALIDARG;
        };
        match self.match_format(fmt) {
            Ok(_) => S_OK,
            Err(hr) => hr,
        }
    }

    fn GetCanonicalFormatEtc(
        &self,
        pformatectin: *const FORMATETC,
        pformatetcout: *mut FORMATETC,
    ) -> HRESULT {
        if let (Some(in_fmt), Some(out_fmt)) =
            (unsafe { pformatectin.as_ref() }, unsafe { pformatetcout.as_mut() })
        {
            *out_fmt = *in_fmt;
            out_fmt.ptd = ptr::null_mut();
        }
        DATA_S_SAMEFORMATETC
    }

    fn SetData(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *const STGMEDIUM,
        _frelease: BOOL,
    ) -> windows_core::Result<()> {
        Err(WinError::from(E_NOTIMPL))
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> windows_core::Result<IEnumFORMATETC> {
        if dwdirection != DATADIR_GET.0 as u32 {
            return Err(WinError::from(E_NOTIMPL));
        }
        let enumerator: IEnumFORMATETC = FormatEnumerator {
            formats: vec![
                format_etc(CF_HDROP.0, TYMED_HGLOBAL.0 as u32, -1),
                format_etc(
                    self.formats.preferred_drop_effect,
                    TYMED_HGLOBAL.0 as u32,
                    -1,
                ),
            ],
            index: AtomicUsize::new(0),
        }
        .into();
        Ok(enumerator)
    }

    fn DAdvise(
        &self,
        _pformatetc: *const FORMATETC,
        _advf: u32,
        _padvsink: Ref<'_, IAdviseSink>,
    ) -> windows_core::Result<u32> {
        Err(WinError::from(OLE_E_ADVISENOTSUPPORTED))
    }

    fn DUnadvise(&self, _dwconnection: u32) -> windows_core::Result<()> {
        Err(WinError::from(OLE_E_ADVISENOTSUPPORTED))
    }

    fn EnumDAdvise(&self) -> windows_core::Result<IEnumSTATDATA> {
        Err(WinError::from(OLE_E_ADVISENOTSUPPORTED))
    }
}

// ---------------------------------------------------------------------------
// VirtualFileStream (IStream wrapping Box<dyn Read + Send>)
// ---------------------------------------------------------------------------

struct StreamState {
    reader: Box<dyn Read + Send>,
    position: u64,
}

#[implement(IStream, ISequentialStream)]
struct VirtualFileStream {
    name: String,
    size: Option<u64>,
    state: Mutex<StreamState>,
}

impl ISequentialStream_Impl for VirtualFileStream_Impl {
    fn Read(&self, pv: *mut c_void, cb: u32, pcbread: *mut u32) -> HRESULT {
        if pv.is_null() {
            return E_POINTER;
        }
        if cb == 0 {
            if !pcbread.is_null() {
                unsafe { *pcbread = 0 };
            }
            return S_OK;
        }
        let mut guard = match self.state.lock() {
            Ok(g) => g,
            Err(_) => return STG_E_READFAULT,
        };
        let out = unsafe { std::slice::from_raw_parts_mut(pv as *mut u8, cb as usize) };
        let mut total_read = 0usize;
        while total_read < out.len() {
            match guard.reader.read(&mut out[total_read..]) {
                Ok(0) => break,
                Ok(n) => {
                    total_read += n;
                    guard.position = guard.position.saturating_add(n as u64);
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == std::io::ErrorKind::ConnectionAborted => {
                    tracing::info!(name = %self.name, "VirtualFileStream::Read cancelled by user");
                    if !pcbread.is_null() {
                        unsafe { *pcbread = total_read as u32 };
                    }
                    return HRESULT_ERROR_CANCELLED;
                }
                Err(err) => {
                    tracing::warn!(
                        name = %self.name,
                        error = %err,
                        "VirtualFileStream::Read failed"
                    );
                    if !pcbread.is_null() {
                        unsafe { *pcbread = total_read as u32 };
                    }
                    return STG_E_READFAULT;
                }
            }
        }
        if !pcbread.is_null() {
            unsafe { *pcbread = total_read as u32 };
        }
        if total_read == cb as usize { S_OK } else { S_FALSE }
    }

    fn Write(&self, _pv: *const c_void, _cb: u32, _pcbwritten: *mut u32) -> HRESULT {
        STG_E_INVALIDFUNCTION
    }
}

impl IStream_Impl for VirtualFileStream_Impl {
    fn Seek(
        &self,
        dlibmove: i64,
        dworigin: STREAM_SEEK,
        plibnewposition: *mut u64,
    ) -> windows_core::Result<()> {
        let guard = self
            .state
            .lock()
            .map_err(|_| WinError::from(STG_E_READFAULT))?;
        let new_pos = match dworigin {
            STREAM_SEEK_CUR if dlibmove == 0 => guard.position,
            STREAM_SEEK_SET if dlibmove >= 0 && dlibmove as u64 == guard.position => {
                guard.position
            }
            STREAM_SEEK_END if dlibmove == 0 => self.size.unwrap_or(guard.position),
            _ => return Err(WinError::from(STG_E_INVALIDFUNCTION)),
        };
        if !plibnewposition.is_null() {
            unsafe { *plibnewposition = new_pos };
        }
        Ok(())
    }

    fn SetSize(&self, _libnewsize: u64) -> windows_core::Result<()> {
        Err(WinError::from(E_NOTIMPL))
    }

    fn CopyTo(
        &self,
        _pstm: Ref<'_, IStream>,
        _cb: u64,
        _pcbread: *mut u64,
        _pcbwritten: *mut u64,
    ) -> windows_core::Result<()> {
        Err(WinError::from(E_NOTIMPL))
    }

    fn Commit(&self, _grfcommitflags: &STGC) -> windows_core::Result<()> {
        Ok(())
    }

    fn Revert(&self) -> windows_core::Result<()> {
        Err(WinError::from(E_NOTIMPL))
    }

    fn LockRegion(
        &self,
        _liboffset: u64,
        _cb: u64,
        _dwlocktype: &LOCKTYPE,
    ) -> windows_core::Result<()> {
        Err(WinError::from(STG_E_INVALIDFUNCTION))
    }

    fn UnlockRegion(&self, _liboffset: u64, _cb: u64, _dwlocktype: u32) -> windows_core::Result<()> {
        Err(WinError::from(STG_E_INVALIDFUNCTION))
    }

    fn Stat(&self, pstatstg: *mut STATSTG, grfstatflag: &STATFLAG) -> windows_core::Result<()> {
        let stat = unsafe { pstatstg.as_mut() }.ok_or_else(|| WinError::from(E_POINTER))?;
        *stat = STATSTG::default();
        stat.r#type = STGTY_STREAM.0 as u32;
        if let Some(sz) = self.size {
            stat.cbSize = sz;
        }
        if (grfstatflag.0 & STATFLAG_NONAME.0) == 0 {
            let wide: Vec<u16> = self.name.encode_utf16().chain(std::iter::once(0)).collect();
            let byte_len = wide.len() * size_of::<u16>();
            let mem = unsafe { CoTaskMemAlloc(byte_len) } as *mut u16;
            if !mem.is_null() {
                unsafe { ptr::copy_nonoverlapping(wide.as_ptr(), mem, wide.len()) };
                stat.pwcsName = PWSTR(mem);
            }
        }
        Ok(())
    }

    fn Clone(&self) -> windows_core::Result<IStream> {
        Err(WinError::from(E_NOTIMPL))
    }
}

// ---------------------------------------------------------------------------
// VirtualFilesDataObject (CFSTR_FILEDESCRIPTORW + CFSTR_FILECONTENTS + Async)
// ---------------------------------------------------------------------------

#[implement(IDataObject, IDataObjectAsyncCapability)]
struct VirtualFilesDataObject {
    formats: DragFormats,
    entries: Vec<VirtualDragEntry>,
    open_stream: VirtualStreamFactory,
    async_mode: AtomicBool,
    in_operation: AtomicBool,
    async_started: Arc<AtomicBool>,
}

impl VirtualFilesDataObject {
    fn query_format(&self, fmt: &FORMATETC) -> Result<u16, HRESULT> {
        if fmt.dwAspect != DVASPECT_CONTENT.0 {
            return Err(DV_E_FORMATETC);
        }
        if fmt.cfFormat == self.formats.file_descriptor_w {
            if (fmt.tymed & TYMED_HGLOBAL.0 as u32) == 0 {
                return Err(DV_E_TYMED);
            }
            if fmt.lindex != -1 {
                return Err(DV_E_LINDEX);
            }
            return Ok(self.formats.file_descriptor_w);
        }
        if fmt.cfFormat == self.formats.file_contents {
            if (fmt.tymed & TYMED_ISTREAM.0 as u32) == 0 {
                return Err(DV_E_TYMED);
            }
            if fmt.lindex != -1
                && (fmt.lindex < 0 || (fmt.lindex as usize) >= self.entries.len())
            {
                return Err(DV_E_LINDEX);
            }
            return Ok(self.formats.file_contents);
        }
        if fmt.cfFormat == self.formats.preferred_drop_effect {
            if (fmt.tymed & TYMED_HGLOBAL.0 as u32) == 0 {
                return Err(DV_E_TYMED);
            }
            if fmt.lindex != -1 {
                return Err(DV_E_LINDEX);
            }
            return Ok(self.formats.preferred_drop_effect);
        }
        Err(DV_E_FORMATETC)
    }
}

impl IDataObject_Impl for VirtualFilesDataObject_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> windows_core::Result<STGMEDIUM> {
        let fmt = unsafe { pformatetcin.as_ref() }.ok_or_else(|| WinError::from(E_INVALIDARG))?;
        let matched = self.query_format(fmt).map_err(WinError::from)?;

        if matched == self.formats.file_descriptor_w {
            let bytes = build_file_group_descriptor_w(&self.entries);
            return hglobal_medium(&bytes);
        }

        if matched == self.formats.preferred_drop_effect {
            return preferred_copy_medium();
        }

        // CFSTR_FILECONTENTS: Explorer passes `lindex = 0..N` (or `-1` for index 0).
        let idx = if fmt.lindex < 0 { 0 } else { fmt.lindex as usize };
        let entry = self
            .entries
            .get(idx)
            .ok_or_else(|| WinError::from(DV_E_LINDEX))?;

        let reader: Box<dyn Read + Send> = if entry.is_dir {
            Box::new(std::io::empty())
        } else {
            (self.open_stream)(idx, entry).map_err(|err| {
                if err.kind() == std::io::ErrorKind::ConnectionAborted {
                    return WinError::from(HRESULT_ERROR_CANCELLED);
                }
                tracing::warn!(
                    index = idx,
                    path = %entry.relative_path,
                    error = %err,
                    "failed to open virtual drag stream"
                );
                WinError::from(STG_E_READFAULT)
            })?
        };

        let stream: IStream = VirtualFileStream {
            name: entry.relative_path.clone(),
            size: entry.size,
            state: Mutex::new(StreamState {
                reader,
                position: 0,
            }),
        }
        .into();

        Ok(STGMEDIUM {
            tymed: TYMED_ISTREAM.0 as u32,
            u: STGMEDIUM_0 {
                pstm: ManuallyDrop::new(Some(stream)),
            },
            pUnkForRelease: ManuallyDrop::new(None),
        })
    }

    fn GetDataHere(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *mut STGMEDIUM,
    ) -> windows_core::Result<()> {
        Err(WinError::from(E_NOTIMPL))
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        let Some(fmt) = (unsafe { pformatetc.as_ref() }) else {
            return E_INVALIDARG;
        };
        match self.query_format(fmt) {
            Ok(_) => S_OK,
            Err(hr) => hr,
        }
    }

    fn GetCanonicalFormatEtc(
        &self,
        pformatectin: *const FORMATETC,
        pformatetcout: *mut FORMATETC,
    ) -> HRESULT {
        if let (Some(in_fmt), Some(out_fmt)) =
            (unsafe { pformatectin.as_ref() }, unsafe { pformatetcout.as_mut() })
        {
            *out_fmt = *in_fmt;
            out_fmt.ptd = ptr::null_mut();
        }
        DATA_S_SAMEFORMATETC
    }

    fn SetData(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *const STGMEDIUM,
        _frelease: BOOL,
    ) -> windows_core::Result<()> {
        Err(WinError::from(E_NOTIMPL))
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> windows_core::Result<IEnumFORMATETC> {
        if dwdirection != DATADIR_GET.0 as u32 {
            return Err(WinError::from(E_NOTIMPL));
        }
        let enumerator: IEnumFORMATETC = FormatEnumerator {
            formats: vec![
                format_etc(self.formats.file_descriptor_w, TYMED_HGLOBAL.0 as u32, -1),
                format_etc(self.formats.file_contents, TYMED_ISTREAM.0 as u32, -1),
                format_etc(
                    self.formats.preferred_drop_effect,
                    TYMED_HGLOBAL.0 as u32,
                    -1,
                ),
            ],
            index: AtomicUsize::new(0),
        }
        .into();
        Ok(enumerator)
    }

    fn DAdvise(
        &self,
        _pformatetc: *const FORMATETC,
        _advf: u32,
        _padvsink: Ref<'_, IAdviseSink>,
    ) -> windows_core::Result<u32> {
        Err(WinError::from(OLE_E_ADVISENOTSUPPORTED))
    }

    fn DUnadvise(&self, _dwconnection: u32) -> windows_core::Result<()> {
        Err(WinError::from(OLE_E_ADVISENOTSUPPORTED))
    }

    fn EnumDAdvise(&self) -> windows_core::Result<IEnumSTATDATA> {
        Err(WinError::from(OLE_E_ADVISENOTSUPPORTED))
    }
}

impl IDataObjectAsyncCapability_Impl for VirtualFilesDataObject_Impl {
    fn SetAsyncMode(&self, fdoopasync: BOOL) -> windows_core::Result<()> {
        self.async_mode.store(fdoopasync.as_bool(), Ordering::Release);
        Ok(())
    }

    fn GetAsyncMode(&self) -> windows_core::Result<BOOL> {
        Ok(BOOL(i32::from(self.async_mode.load(Ordering::Acquire))))
    }

    fn StartOperation(&self, _pbcreserved: Ref<'_, IBindCtx>) -> windows_core::Result<()> {
        self.in_operation.store(true, Ordering::Release);
        self.async_started.store(true, Ordering::Release);
        Ok(())
    }

    fn InOperation(&self) -> windows_core::Result<BOOL> {
        Ok(BOOL(i32::from(self.in_operation.load(Ordering::Acquire))))
    }

    fn EndOperation(
        &self,
        _hresult: HRESULT,
        _pbcreserved: Ref<'_, IBindCtx>,
        _dweffects: u32,
    ) -> windows_core::Result<()> {
        self.in_operation.store(false, Ordering::Release);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn hdrop_bytes_encode_header_and_double_null_utf16_paths() {
        let bytes = build_hdrop_bytes(&[
            LocalDragFile {
                path: PathBuf::from(r"C:\tmp\a.txt"),
                is_dir: false,
            },
            LocalDragFile {
                path: PathBuf::from(r"C:\tmp\中文.log"),
                is_dir: false,
            },
        ]);
        let header_size = size_of::<DROPFILES>();
        let header: DROPFILES = unsafe { ptr::read_unaligned(bytes.as_ptr() as *const DROPFILES) };
        let p_files = header.pFiles;
        let f_wide = header.fWide;
        assert_eq!(p_files as usize, header_size);
        assert!(f_wide.as_bool());

        let tail = &bytes[header_size..];
        let units: Vec<u16> = tail
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        // Ends with double null terminator.
        assert_eq!(units[units.len() - 2..], [0, 0]);
        let parts: Vec<String> = units[..units.len() - 2]
            .split(|&u| u == 0)
            .map(String::from_utf16_lossy)
            .collect();
        assert_eq!(parts, vec![r"C:\tmp\a.txt", r"C:\tmp\中文.log"]);
    }

    #[test]
    fn file_group_descriptor_encodes_count_flags_sizes_and_names() {
        let bytes = build_file_group_descriptor_w(&[
            VirtualDragEntry {
                relative_path: r"logs\app.log".to_string(),
                is_dir: false,
                size: Some(0x0000_0001_0000_0042),
                modified_secs: Some(1_704_067_200),
            },
            VirtualDragEntry {
                relative_path: "logs".to_string(),
                is_dir: true,
                size: None,
                modified_secs: None,
            },
        ]);
        let count = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        assert_eq!(count, 2);

        let d0: FILEDESCRIPTORW =
            unsafe { ptr::read_unaligned(bytes.as_ptr().add(4) as *const FILEDESCRIPTORW) };
        let d0_flags = d0.dwFlags;
        let d0_hi = d0.nFileSizeHigh;
        let d0_lo = d0.nFileSizeLow;
        let d0_attrs = d0.dwFileAttributes;
        assert_ne!(d0_flags & FD_FILESIZE.0 as u32, 0);
        assert_ne!(d0_flags & FD_WRITESTIME.0 as u32, 0);
        assert_eq!(d0_hi, 1);
        assert_eq!(d0_lo, 0x42);
        assert_eq!(d0_attrs, FILE_ATTRIBUTE_NORMAL.0);
        let name0 = {
            let arr = d0.cFileName;
            let len = arr.iter().position(|&c| c == 0).unwrap_or(arr.len());
            String::from_utf16_lossy(&arr[..len])
        };
        assert_eq!(name0, r"logs\app.log");

        let d1: FILEDESCRIPTORW = unsafe {
            ptr::read_unaligned(
                bytes.as_ptr().add(4 + size_of::<FILEDESCRIPTORW>()) as *const FILEDESCRIPTORW
            )
        };
        let d1_attrs = d1.dwFileAttributes;
        let d1_flags = d1.dwFlags;
        assert_eq!(d1_attrs, FILE_ATTRIBUTE_DIRECTORY.0);
        assert_eq!(d1_flags & FD_FILESIZE.0 as u32, 0);
    }

    #[test]
    fn virtual_file_stream_reads_all_bytes_and_reports_stat() {
        let payload = b"hello from crabport sftp stream!".to_vec();
        let stream: IStream = VirtualFileStream {
            name: "hello.txt".to_string(),
            size: Some(payload.len() as u64),
            state: Mutex::new(StreamState {
                reader: Box::new(std::io::Cursor::new(payload.clone())),
                position: 0,
            }),
        }
        .into();

        let mut stat = STATSTG::default();
        unsafe { stream.Stat(&mut stat, STATFLAG_NONAME).unwrap() };
        assert_eq!(stat.cbSize, payload.len() as u64);

        let mut out = vec![0u8; 64];
        let mut read = 0u32;
        let hr = unsafe { stream.Read(out.as_mut_ptr() as *mut c_void, 64, Some(&mut read)) };
        assert_eq!(hr, S_FALSE); // EOF reached before 64 bytes
        assert_eq!(&out[..read as usize], payload.as_slice());

        let mut pos = 0u64;
        unsafe { stream.Seek(0, STREAM_SEEK_CUR, Some(&mut pos)).unwrap() };
        assert_eq!(pos, payload.len() as u64);
    }

    #[test]
    fn virtual_file_stream_maps_user_cancel_to_error_cancelled_hresult() {
        struct CancelledReader;
        impl Read for CancelledReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionAborted,
                    "transfer cancelled",
                ))
            }
        }

        let stream: IStream = VirtualFileStream {
            name: "cancelled.bin".to_string(),
            size: Some(1024),
            state: Mutex::new(StreamState {
                reader: Box::new(CancelledReader),
                position: 0,
            }),
        }
        .into();

        let mut out = vec![0u8; 64];
        let mut read = 0u32;
        let hr = unsafe { stream.Read(out.as_mut_ptr() as *mut c_void, 64, Some(&mut read)) };
        assert_eq!(hr, HRESULT_ERROR_CANCELLED);
        assert_eq!(read, 0);
    }
}

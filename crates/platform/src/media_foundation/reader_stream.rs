//! A read-only IStream over the already opened media byte reader.

use filmcraft_media::reader::SharedReader;
use std::ffi::c_void;
use std::sync::Mutex;
use windows::Win32::Foundation::{E_ACCESSDENIED, E_FAIL, E_NOTIMPL, E_POINTER, S_FALSE, S_OK, STG_E_INVALIDFUNCTION};
use windows::Win32::System::Com::{
    ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE, STATFLAG, STATSTG, STGC, STGM_READ, STGTY_STREAM, STREAM_SEEK, STREAM_SEEK_CUR, STREAM_SEEK_END,
    STREAM_SEEK_SET,
};
use windows::core::{HRESULT, Ref, Result, implement};

#[implement(IStream)]
struct ReaderStream {
    source: SharedReader,
    pos: Mutex<u64>,
}

pub(super) fn stream(source: SharedReader) -> IStream {
    ReaderStream { source, pos: Mutex::new(0) }.into()
}

impl ISequentialStream_Impl for ReaderStream_Impl {
    fn Read(&self, dst: *mut c_void, count: u32, received: *mut u32) -> HRESULT {
        if !received.is_null() {
            // SAFETY: the COM caller supplies a writable count pointer, or null.
            unsafe { received.write(0) };
        }
        if count == 0 {
            return S_OK;
        }
        if dst.is_null() {
            return E_POINTER;
        }
        let Ok(mut pos) = self.pos.lock() else { return E_FAIL };
        let n = (self.source.len().saturating_sub(*pos)).min(u64::from(count)) as usize;
        if n > isize::MAX as usize {
            return STG_E_INVALIDFUNCTION;
        }
        if n != 0 {
            // SAFETY: Read receives a mutable buffer of count bytes. n is bounded by count.
            let bytes = unsafe { std::slice::from_raw_parts_mut(dst.cast::<u8>(), n) };
            if self.source.read_at(*pos, bytes).is_err() {
                return E_FAIL;
            }
            *pos += n as u64;
        }
        if !received.is_null() {
            // SAFETY: the non-null out-pointer was supplied by the COM caller.
            unsafe { received.write(n as u32) };
        }
        if n == count as usize { S_OK } else { S_FALSE }
    }

    fn Write(&self, _src: *const c_void, _count: u32, written: *mut u32) -> HRESULT {
        if !written.is_null() {
            // SAFETY: the caller supplies a writable count pointer, or null.
            unsafe { written.write(0) };
        }
        E_ACCESSDENIED
    }
}

impl IStream_Impl for ReaderStream_Impl {
    fn Seek(&self, delta: i64, kind: STREAM_SEEK, result: *mut u64) -> Result<()> {
        let mut pos = self.pos.lock().map_err(|_| E_FAIL)?;
        let base = match kind {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => *pos,
            STREAM_SEEK_END => self.source.len(),
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        *pos = base.checked_add_signed(delta).ok_or(STG_E_INVALIDFUNCTION)?;
        if !result.is_null() {
            // SAFETY: Seek's optional pointer is writable by contract.
            unsafe { result.write(*pos) };
        }
        Ok(())
    }

    fn SetSize(&self, _new_size: u64) -> Result<()> {
        Err(E_ACCESSDENIED.into())
    }
    fn CopyTo(&self, _stream: Ref<IStream>, _bytes: u64, _read: *mut u64, _written: *mut u64) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn Commit(&self, _flags: &STGC) -> Result<()> {
        Ok(())
    }
    fn Revert(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn LockRegion(&self, _offset: u64, _len: u64, _kind: &LOCKTYPE) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
    fn UnlockRegion(&self, _offset: u64, _len: u64, _kind: u32) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn Stat(&self, stat: *mut STATSTG, _flags: &STATFLAG) -> Result<()> {
        if stat.is_null() {
            return Err(E_POINTER.into());
        }
        let value = STATSTG { r#type: STGTY_STREAM.0 as u32, cbSize: self.source.len(), grfMode: STGM_READ, ..Default::default() };
        // SAFETY: we checked the caller's writable STATSTG pointer for null.
        unsafe { stat.write(value) };
        Ok(())
    }

    fn Clone(&self) -> Result<IStream> {
        let position = *self.pos.lock().map_err(|_| E_FAIL)?;
        Ok(ReaderStream { source: self.source.clone(), pos: Mutex::new(position) }.into())
    }
}

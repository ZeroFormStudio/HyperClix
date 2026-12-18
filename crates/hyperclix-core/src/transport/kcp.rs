//! Safe Rust wrapper around the vendored KCP C implementation.

use crate::Result;
use anyhow::Context as _;
use std::{
    ffi::{c_char, c_int, c_long, c_void},
    ptr::NonNull,
};

unsafe extern "C" {
    fn ikcp_create(conv: u32, user: *mut c_void) -> *mut c_void;
    fn ikcp_release(kcp: *mut c_void);
    fn ikcp_setoutput(
        kcp: *mut c_void,
        callback: unsafe extern "C" fn(*const c_char, c_int, *mut c_void, *mut c_void) -> c_int,
    );
    fn ikcp_send(kcp: *mut c_void, data: *const c_char, len: c_int) -> c_int;
    fn ikcp_input(kcp: *mut c_void, data: *const c_char, len: c_long) -> c_int;
    fn ikcp_update(kcp: *mut c_void, current: u32);
    fn ikcp_flush(kcp: *mut c_void);
    fn ikcp_peeksize(kcp: *const c_void) -> c_int;
    fn ikcp_waitsnd(kcp: *const c_void) -> c_int;
    fn ikcp_recv(kcp: *mut c_void, buffer: *mut c_char, len: c_int) -> c_int;
    fn ikcp_wndsize(kcp: *mut c_void, snd: c_int, rcv: c_int) -> c_int;
    fn ikcp_nodelay(
        kcp: *mut c_void,
        nodelay: c_int,
        interval: c_int,
        resend: c_int,
        nc: c_int,
    ) -> c_int;
}

#[derive(Default)]
struct OutputQueue(Vec<Vec<u8>>);

pub(crate) struct Kcp {
    handle: NonNull<c_void>,
    // Raw heap allocation passed as `user` to `ikcp_create` so moving `Kcp` never
    // retags or invalidates the pointer held by C. Reclaimed in `Drop` after `ikcp_release`.
    output: NonNull<OutputQueue>,
}

// A Kcp instance belongs to one async actor. C never retains a thread-local pointer.
unsafe impl Send for Kcp {}

unsafe extern "C" fn emit(
    data: *const c_char,
    len: c_int,
    _: *mut c_void,
    user: *mut c_void,
) -> c_int {
    if data.is_null() || user.is_null() || len <= 0 {
        return 0;
    }
    // SAFETY: `Kcp` owns `user` for the lifetime of the C handle and only calls into
    // libkcp synchronously through `&mut self`, so no alias to `OutputQueue` exists.
    unsafe {
        let queue = &mut *user.cast::<OutputQueue>();
        queue
            .0
            .push(std::slice::from_raw_parts(data.cast::<u8>(), len as usize).to_vec());
    }
    0
}

impl Kcp {
    pub fn new() -> Result<Self> {
        let output = NonNull::from(Box::leak(Box::<OutputQueue>::default()));
        let Some(handle) = NonNull::new(unsafe { ikcp_create(0x12345678, output.as_ptr().cast()) })
        else {
            // SAFETY: `output` was allocated via `Box::leak` above and C never took ownership.
            unsafe { drop(Box::from_raw(output.as_ptr())) };
            anyhow::bail!("KCP allocation failed");
        };
        unsafe {
            ikcp_setoutput(handle.as_ptr(), emit);
            ikcp_wndsize(handle.as_ptr(), 4096, 4096);
            ikcp_nodelay(handle.as_ptr(), 1, 10, 2, 1);
        }
        Ok(Self { handle, output })
    }

    pub fn send(&mut self, data: &[u8]) -> Result<()> {
        let len = c_int::try_from(data.len()).context("KCP payload exceeds c_int::MAX")?;
        let result = unsafe { ikcp_send(self.handle.as_ptr(), data.as_ptr().cast(), len) };
        anyhow::ensure!(result >= 0, "KCP send failed: {result}");
        Ok(())
    }

    pub fn input(&mut self, packet: &[u8]) -> Result<()> {
        let len = c_long::try_from(packet.len()).context("KCP datagram exceeds c_long::MAX")?;
        let result = unsafe { ikcp_input(self.handle.as_ptr(), packet.as_ptr().cast(), len) };
        anyhow::ensure!(result >= 0, "KCP rejected datagram: {result}");
        Ok(())
    }

    pub fn update(&mut self, current: u32) {
        unsafe { ikcp_update(self.handle.as_ptr(), current) }
    }
    pub fn flush(&mut self) {
        unsafe { ikcp_flush(self.handle.as_ptr()) }
    }
    pub fn wait_snd(&self) -> usize {
        unsafe { ikcp_waitsnd(self.handle.as_ptr()) }.max(0) as usize
    }
    pub fn output(&mut self) -> Vec<Vec<u8>> {
        // SAFETY: `&mut self` guarantees no C callback is concurrently executing.
        unsafe { std::mem::take(&mut (*self.output.as_ptr()).0) }
    }
    pub fn receive(&mut self) -> Result<Option<Vec<u8>>> {
        let length = unsafe { ikcp_peeksize(self.handle.as_ptr()) };
        if length < 0 {
            return Ok(None);
        }
        let mut buffer = vec![0; length as usize];
        let count = unsafe { ikcp_recv(self.handle.as_ptr(), buffer.as_mut_ptr().cast(), length) };
        anyhow::ensure!(count >= 0, "KCP receive failed: {count}");
        buffer.truncate(count as usize);
        Ok(Some(buffer))
    }
}

impl Drop for Kcp {
    fn drop(&mut self) {
        // SAFETY: release the C handle first so `emit` can never observe a freed `output`.
        unsafe {
            ikcp_release(self.handle.as_ptr());
            drop(Box::from_raw(self.output.as_ptr()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Kcp;

    #[test]
    fn kcp_roundtrips_payload_across_move() {
        let tx = Kcp::new().unwrap();
        let mut rx = Kcp::new().unwrap();
        let mut moved_tx = tx;
        moved_tx.send(b"hello-kcp").unwrap();
        moved_tx.update(10);
        moved_tx.flush();
        let packets = moved_tx.output();
        assert!(!packets.is_empty());
        for pkt in packets {
            rx.input(&pkt).unwrap();
        }
        rx.update(20);
        assert_eq!(
            rx.receive().unwrap().as_deref(),
            Some(b"hello-kcp".as_slice())
        );
    }
}

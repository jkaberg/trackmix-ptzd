//! SysV segments of one stream ring, attached SHM_RDONLY: ptzd can never
//! write into Reolink's rings.
use crate::ring::Mem;
use nix::libc;
use std::io;

pub struct Shm {
    hdr: (*const u8, usize),
    data: (*const u8, usize),
}

// The mappings are read-only and stay valid until Drop.
unsafe impl Send for Shm {}

/// Data ring key = header key + this (four pairs checked on the camera).
pub const DATA_KEY_OFFSET: i32 = 0x4f0;

fn attach(key: i32) -> io::Result<(*const u8, usize)> {
    // SAFETY: plain syscalls; size from IPC_STAT; read-only attach.
    unsafe {
        let id = libc::shmget(key, 0, 0);
        if id < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut ds: libc::shmid_ds = std::mem::zeroed();
        if libc::shmctl(id, libc::IPC_STAT, &mut ds) != 0 {
            return Err(io::Error::last_os_error());
        }
        let p = libc::shmat(id, std::ptr::null(), libc::SHM_RDONLY);
        if p as isize == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok((p as *const u8, ds.shm_segsz))
    }
}

impl Shm {
    pub fn open(key: i32) -> io::Result<Shm> {
        let data_key = key.checked_add(DATA_KEY_OFFSET).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let hdr = attach(key)?;
        match attach(data_key) {
            Ok(data) => Ok(Shm { hdr, data }),
            Err(e) => {
                // SAFETY: attached above.
                unsafe { libc::shmdt(hdr.0 as *const libc::c_void) };
                Err(e)
            }
        }
    }
}

impl Drop for Shm {
    fn drop(&mut self) {
        // SAFETY: both attached in open().
        unsafe {
            libc::shmdt(self.hdr.0 as *const libc::c_void);
            libc::shmdt(self.data.0 as *const libc::c_void);
        }
    }
}

impl Mem for Shm {
    fn word(&self, off: usize) -> u32 {
        if !off.is_multiple_of(4) || off + 4 > self.hdr.1 {
            return 0;
        }
        // SAFETY: in range and aligned; the other process writes it, hence volatile.
        unsafe { std::ptr::read_volatile(self.hdr.0.add(off) as *const u32) }
    }
    fn data_len(&self) -> usize {
        self.data.1
    }
    fn copy(&self, off: usize, out: &mut [u8]) -> bool {
        if off.checked_add(out.len()).is_none_or(|e| e > self.data.1) {
            return false;
        }
        // SAFETY: in range. Another process writes these bytes (formally a race in
        // Rust's model, as for any shm reader without shared atomics): the copy is
        // validated, and a record the writer lapped is rejected (ring.rs).
        unsafe { std::ptr::copy_nonoverlapping(self.data.0.add(off), out.as_mut_ptr(), out.len()) };
        true
    }
}

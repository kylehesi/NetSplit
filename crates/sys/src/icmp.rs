//! Ping. Works without administrator rights.

use std::io;
use std::net::Ipv4Addr;
use std::ptr;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    IcmpCloseHandle, IcmpCreateFile, IcmpSendEcho2Ex, ICMP_ECHO_REPLY,
};

const IP_SUCCESS: u32 = 0;
/// Room Windows asks for besides the reply itself: 8 bytes for an ICMP error and an
/// IO_STATUS_BLOCK.
const EXTRA: usize = 8 + 16;

pub struct Pinger(HANDLE);

// The handle isn't tied to a thread.
unsafe impl Send for Pinger {}

impl Pinger {
    pub fn new() -> io::Result<Self> {
        let handle = unsafe { IcmpCreateFile() };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(handle))
    }

    /// Pings `dst` from the adapter that owns the address `src`; `None` means no answer.
    /// Blocks for up to `timeout`.
    pub fn ping(&self, src: Ipv4Addr, dst: Ipv4Addr, timeout: Duration) -> Option<Duration> {
        let data = [0u8; 32];
        const REPLY: usize = size_of::<ICMP_ECHO_REPLY>() + 32 + EXTRA;
        let mut reply = [0u64; REPLY.div_ceil(8)]; // u64: the reply must be aligned
        let address = |ip: Ipv4Addr| u32::from_ne_bytes(ip.octets());
        let sent = Instant::now();
        let replies = unsafe {
            IcmpSendEcho2Ex(
                self.0,
                ptr::null_mut(),
                None,
                ptr::null(),
                address(src),
                address(dst),
                data.as_ptr().cast(),
                data.len() as u16,
                ptr::null(),
                reply.as_mut_ptr().cast(),
                size_of_val(&reply) as u32,
                timeout.as_millis() as u32,
            )
        };
        // Measured here because Windows only reports whole milliseconds.
        let elapsed = sent.elapsed();
        let status = unsafe { (*reply.as_ptr().cast::<ICMP_ECHO_REPLY>()).Status };
        (replies > 0 && status == IP_SUCCESS).then_some(elapsed)
    }
}

impl Drop for Pinger {
    fn drop(&mut self) {
        unsafe { IcmpCloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pings_this_computer() {
        let pinger = Pinger::new().unwrap();
        let localhost = Ipv4Addr::LOCALHOST;
        let answer = pinger.ping(localhost, localhost, Duration::from_secs(1));
        assert!(answer.is_some_and(|rtt| rtt < Duration::from_millis(500)));
    }
}

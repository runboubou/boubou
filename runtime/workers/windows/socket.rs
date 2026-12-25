//! Reserve a port without listening. Only the assigned Python may redeem its duplicate.

use anyhow::{Result, ensure};
use std::{
    net::{Ipv4Addr, SocketAddr, TcpListener},
    os::windows::io::{AsRawSocket, FromRawSocket},
    ptr::null,
};
use windows_sys::Win32::Networking::WinSock::{
    AF_INET, INVALID_SOCKET, IPPROTO_TCP, SO_EXCLUSIVEADDRUSE, SOCK_STREAM, SOCKADDR_IN,
    SOL_SOCKET, WSA_FLAG_NO_HANDLE_INHERIT, WSA_FLAG_OVERLAPPED, WSACleanup, WSADATA,
    WSADuplicateSocketW, WSAPROTOCOL_INFOW, WSASocketW, WSAStartup, bind, setsockopt,
};

struct Winsock;

impl Drop for Winsock {
    fn drop(&mut self) {
        // SAFETY: balances our successful WSAStartup after closing the socket.
        unsafe { WSACleanup() };
    }
}

pub(super) struct Reservation {
    socket: TcpListener,
    _winsock: Winsock,
}

impl Reservation {
    pub(super) fn new() -> Result<Self> {
        // SAFETY: WSADATA has the native layout. Keep this startup reference
        // through bind and duplication, including on early returns.
        ensure!(
            unsafe { WSAStartup(0x0202, &mut WSADATA::default()) } == 0,
            "Cannot start Winsock."
        );
        let winsock = Winsock;
        // SAFETY: IPv4 TCP with no custom provider. The socket is ours on success.
        let raw = unsafe {
            WSASocketW(
                AF_INET.into(),
                SOCK_STREAM,
                IPPROTO_TCP,
                null(),
                0,
                WSA_FLAG_NO_HANDLE_INHERIT | WSA_FLAG_OVERLAPPED,
            )
        };
        ensure!(raw != INVALID_SOCKET, "Cannot create the T1 socket.");
        // SAFETY: take the sole descriptor without calling TcpListener::bind (which listens).
        let socket = unsafe { TcpListener::from_raw_socket(raw as _) };
        let exclusive = 1i32;
        let mut address = SOCKADDR_IN {
            sin_family: AF_INET,
            ..Default::default()
        };
        address.sin_addr.S_un.S_addr = u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets());
        // SAFETY: the live socket, BOOL and sockaddr_in match the Winsock argument sizes.
        ensure!(
            unsafe {
                setsockopt(
                    raw,
                    SOL_SOCKET,
                    SO_EXCLUSIVEADDRUSE,
                    (&raw const exclusive).cast(),
                    size_of::<i32>() as i32,
                ) == 0
                    && bind(
                        raw,
                        (&raw const address).cast(),
                        size_of::<SOCKADDR_IN>() as i32,
                    ) == 0
            },
            "Cannot reserve an exclusive T1 loopback port."
        );
        Ok(Self {
            socket,
            _winsock: winsock,
        })
    }

    pub(super) fn address(&self) -> Result<SocketAddr> {
        Ok(self.socket.local_addr()?)
    }

    pub(super) fn duplicate(self, pid: u32) -> Result<[u8; 628]> {
        let mut info = WSAPROTOCOL_INFOW::default();
        // SAFETY: the socket remains open through the call and info is writable.
        ensure!(
            unsafe { WSADuplicateSocketW(self.socket.as_raw_socket() as _, pid, &mut info) } == 0,
            "Cannot share the T1 socket."
        );
        // SAFETY: this Windows structure contains only initialized integer fields
        // and arrays, without padding. The size must match socket.fromshare().
        Ok(unsafe { std::mem::transmute::<WSAPROTOCOL_INFOW, [u8; 628]>(info) })
    }
}

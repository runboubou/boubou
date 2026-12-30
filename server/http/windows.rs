mod key_file;
pub(super) use key_file::{lock_file, read_key, read_secret};

/// Refuse any second owner of this loopback port, including a listener
/// that enables SO_REUSEADDR after this service has started.
pub(super) fn listen_local(port: u16) -> std::io::Result<std::net::TcpListener> {
    use socket2::{Domain, Socket, Type};
    use std::{
        io::{Error, ErrorKind},
        net::{Ipv4Addr, SocketAddr},
        os::windows::io::AsRawSocket,
    };
    use windows_sys::Win32::Networking::WinSock::{
        SO_EXCLUSIVEADDRUSE, SOL_SOCKET, SOMAXCONN, WSAEACCES, WSAGetLastError, setsockopt,
    };
    let bind = |socket: &Socket, ip| {
        socket
            .bind(&SocketAddr::from((ip, port)).into())
            .map_err(|error| {
                if error.raw_os_error() == Some(WSAEACCES) {
                    Error::from(ErrorKind::AddrInUse)
                } else {
                    error
                }
            })
    };
    // Windows permits an exclusive loopback bind over a wildcard listener
    // owned by the same user. Reserve the wildcard without listening on it
    // until our loopback socket owns the port.
    let wildcard;
    if port != 0 {
        wildcard = Socket::new(Domain::IPV4, Type::STREAM, None)?;
        bind(&wildcard, Ipv4Addr::UNSPECIFIED)?;
    }
    let socket = Socket::new(Domain::IPV4, Type::STREAM, None)?;
    let exclusive = 1i32;
    // SAFETY: the socket is live and the value is a Windows BOOL.
    if unsafe {
        setsockopt(
            socket.as_raw_socket() as _,
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            (&raw const exclusive).cast(),
            size_of_val(&exclusive) as i32,
        )
    } != 0
    {
        return Err(Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    bind(&socket, Ipv4Addr::LOCALHOST)?;
    socket.listen(SOMAXCONN as i32)?;
    Ok(socket.into())
}

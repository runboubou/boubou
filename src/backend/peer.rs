//! Which process holds the other end of a loopback connection, according to the kernel.
use std::{io, net::SocketAddrV4};

/// Whether process `pid` holds the socket that was accepted at `server` from `client`.
#[cfg(target_os = "linux")]
pub(super) fn holds(pid: u32, server: SocketAddrV4, client: SocketAddrV4) -> io::Result<bool> {
    use std::fs;
    // The kernel prints an address as a number in this computer's byte order.
    let hex = |address: SocketAddrV4| {
        let ip = u32::from_ne_bytes(address.ip().octets());
        format!("{ip:08X}:{:04X}", address.port())
    };
    let (server, client) = (hex(server), hex(client));
    let table = fs::read_to_string("/proc/net/tcp")?;
    let Some(inode) = table.lines().find_map(|line| {
        let mut fields = line.split_whitespace().skip(1);
        let found = fields.next()? == server && fields.next()? == client;
        // State, queues, timer, retransmits, owner and timeout come before the inode.
        fields.nth(6).filter(|&inode| found && inode != "0")
    }) else {
        return Ok(false);
    };
    let wanted = format!("socket:[{inode}]");
    for file in fs::read_dir(format!("/proc/{pid}/fd"))? {
        // A file that has just closed is not the one.
        if fs::read_link(file?.path()).is_ok_and(|link| link.as_os_str() == wanted.as_str()) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether process `pid` holds the socket that was accepted at `server` from `client`.
#[cfg(target_os = "macos")]
pub(super) fn holds(pid: u32, server: SocketAddrV4, client: SocketAddrV4) -> io::Result<bool> {
    use std::{mem::size_of, ptr};
    // `struct socket_fdinfo` in <sys/proc_info.h>, which the libc crate does not have.
    const PROC_PIDFDSOCKETINFO: libc::c_int = 3;
    const SIZE: usize = 792;
    const FAMILY: usize = 184;
    const KIND: usize = 256;
    const SOCKINFO_TCP: i32 = 2;
    const CLIENT_PORT: usize = 264;
    const SERVER_PORT: usize = 268;
    const CLIENT_IP: usize = 308;
    const SERVER_IP: usize = 324;

    let pid = pid as libc::c_int;
    let entry = size_of::<libc::proc_fdinfo>();
    // SAFETY: without a buffer, the call only returns the size that it would need.
    let size = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, ptr::null_mut(), 0) };
    if size <= 0 {
        return Err(io::Error::last_os_error());
    }
    // The size has room for a few files opened meanwhile. A caller asks again if more were.
    let mut files: Vec<libc::proc_fdinfo> = Vec::with_capacity(size as usize / entry);
    let room = (files.capacity() * entry) as libc::c_int;
    // SAFETY: the kernel fills at most `room` bytes with whole entries, which are plain numbers.
    unsafe {
        let buffer = files.as_mut_ptr().cast();
        let filled = libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, buffer, room);
        if filled <= 0 {
            return Err(io::Error::last_os_error());
        }
        files.set_len(filled as usize / entry);
    }
    for file in files {
        if file.proc_fdtype != libc::PROX_FDTYPE_SOCKET as u32 {
            continue;
        }
        let mut info = [0u64; SIZE / 8];
        // SAFETY: the buffer is aligned for the struct and as large as it.
        let filled = unsafe {
            libc::proc_pidfdinfo(
                pid,
                file.proc_fd,
                PROC_PIDFDSOCKETINFO,
                info.as_mut_ptr().cast(),
                SIZE as libc::c_int,
            )
        };
        // A file that has just closed is not the one.
        if filled != SIZE as libc::c_int {
            continue;
        }
        let info: Vec<u8> = info.iter().flat_map(|word| word.to_ne_bytes()).collect();
        let field = |at: usize| -> [u8; 4] { info[at..at + 4].try_into().unwrap() };
        let number = |at| i32::from_ne_bytes(field(at));
        // A port is in network order, in the first two bytes of its number.
        let port = |at| u16::from_be_bytes([info[at], info[at + 1]]);
        if number(KIND) == SOCKINFO_TCP
            && number(FAMILY) == libc::AF_INET
            && (field(SERVER_IP), port(SERVER_PORT)) == (server.ip().octets(), server.port())
            && (field(CLIENT_IP), port(CLIENT_PORT)) == (client.ip().octets(), client.port())
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        net::{SocketAddr, TcpListener, TcpStream},
        process::{self, Command},
    };

    #[test]
    fn only_the_process_that_accepted_a_connection_holds_it() {
        let v4 = |address| match address {
            SocketAddr::V4(address) => address,
            SocketAddr::V6(_) => unreachable!(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = v4(listener.local_addr().unwrap());
        let streams = [0; 2].map(|_| TcpStream::connect(server).unwrap());
        let [first, second] = streams
            .each_ref()
            .map(|stream| v4(stream.local_addr().unwrap()));
        let mut other = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let ours = |client| holds(process::id(), server, client).unwrap();

        // A listener does not hold a connection that it has yet to accept.
        assert!(!ours(first) && !ours(second));
        let accepted = listener.accept().unwrap();
        assert_eq!(v4(accepted.1), first);
        assert!(ours(first) && !ours(second));
        assert!(!holds(other.id(), server, first).unwrap());
        // Our own end of the connection is not the engine's.
        assert!(!holds(process::id(), first, first).unwrap());
        drop(accepted);
        assert!(!ours(first));

        other.kill().unwrap();
        other.wait().unwrap();
        assert!(!holds(other.id(), server, second).unwrap_or(false));
    }
}

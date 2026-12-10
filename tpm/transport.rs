//! TPM transports.

use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    os::fd::AsRawFd,
    time::Duration,
};

use crate::Result;

pub(crate) enum Transport {
    File(File),
    Tcp(TcpStream),
}

impl Transport {
    pub(crate) fn open_device(path: &str) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        Ok(Self::File(file))
    }

    pub(crate) fn open_tcp(host: &str, port: u16) -> io::Result<Self> {
        let mut last_error = None;
        for address in (host, port).to_socket_addrs()? {
            match TcpStream::connect_timeout(&address, Duration::from_secs(10)) {
                Ok(stream) => {
                    stream.set_nodelay(true)?;
                    return Ok(Self::Tcp(stream));
                }
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, "no address resolved")))
    }

    pub(crate) fn set_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        match self {
            Self::File(_) => Ok(()),
            Self::Tcp(stream) => {
                stream.set_read_timeout(Some(timeout))?;
                stream.set_write_timeout(Some(timeout))
            }
        }
    }

    pub(crate) fn transact(
        &mut self,
        command: &[u8],
        max_response_size: usize,
        timeout: Duration,
        response: &mut Vec<u8>,
    ) -> Result<()> {
        match self {
            Self::File(file) => {
                file.write_all(command).map_err(crate::Error::Io)?;
                file.flush().map_err(crate::Error::Io)?;
                read_response(file.as_raw_fd(), |buf| file.read(buf), max_response_size, timeout, response)
            }
            Self::Tcp(stream) => {
                stream.write_all(command).map_err(crate::Error::Io)?;
                stream.flush().map_err(crate::Error::Io)?;
                read_response(stream.as_raw_fd(), |buf| stream.read(buf), max_response_size, timeout, response)
            }
        }
    }
}

fn read_response(
    fd: libc::c_int,
    mut read: impl FnMut(&mut [u8]) -> io::Result<usize>,
    max_response_size: usize,
    timeout: Duration,
    response: &mut Vec<u8>,
) -> Result<()> {
    response.clear();
    let mut buffer = [0u8; 4096];
    let mut expected: Option<usize> = None;

    loop {
        if let Some(expected) = expected {
            if response.len() == expected {
                return Ok(());
            }
            if response.len() > expected {
                return Err(crate::Error::Protocol("TPM response exceeds declared size"));
            }
        }

        wait_readable(fd, timeout)?;
        let read_len = match read(&mut buffer) {
            Ok(len) => len,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(crate::Error::Io(error)),
        };
        if read_len == 0 {
            return Err(crate::Error::Protocol("TPM closed the connection"));
        }
        response.extend_from_slice(&buffer[..read_len]);

        if expected.is_none() && response.len() >= 10 {
            let size = u32::from_be_bytes([response[2], response[3], response[4], response[5]]) as usize;
            if size < 10 {
                return Err(crate::Error::Protocol("TPM response is shorter than its header"));
            }
            if size > max_response_size {
                return Err(crate::Error::Protocol("TPM response is too large"));
            }
            expected = Some(size);
        }
    }
}

fn wait_readable(fd: libc::c_int, timeout: Duration) -> Result<()> {
    let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    let mut pollfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: `pollfd` points to one initialized `pollfd` and `nfds` is 1.
        let rc = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
        if rc > 0 {
            if pollfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                return Err(crate::Error::Io(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "TPM device reported an error",
                )));
            }
            return Ok(());
        }
        if rc == 0 {
            return Err(crate::Error::Timeout);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(crate::Error::Io(error));
        }
    }
}

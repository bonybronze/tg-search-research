//! systemd Accept=yes: forward only Telegram API CONNECT to a pinned SSH local forward.
use std::{
    io::{self, BufRead, Write},
    net::{Shutdown, TcpStream},
    os::fd::FromRawFd,
    time::Duration,
};
fn main() -> io::Result<()> {
    // systemd passes the accepted socket as stdin (StandardInput=socket).
    let mut client = unsafe { TcpStream::from_raw_fd(0) };
    client.set_read_timeout(Some(Duration::from_secs(8)))?;
    let mut header = Vec::new();
    {
        let mut reader = io::BufReader::new(&client);
        loop {
            use io::Read;
            if (&mut reader).take(8193).read_until(b'\n', &mut header)? == 0 || header.len() > 8192
            {
                return Ok(());
            }
            if header.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        if !reader.buffer().is_empty() {
            return Ok(());
        }
    }
    if !header.starts_with(b"CONNECT api.telegram.org:443 HTTP/1.1\r\n")
        && !header.starts_with(b"CONNECT api.telegram.org:443 HTTP/1.0\r\n")
    {
        return client.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n");
    }
    let mut upstream = TcpStream::connect("127.0.0.1:17899")?;
    let timeout = Some(Duration::from_secs(120));
    client.set_read_timeout(timeout)?;
    upstream.set_read_timeout(timeout)?;
    client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")?;
    let mut input = client.try_clone()?;
    let mut tx = upstream.try_clone()?;
    std::thread::spawn(move || {
        let _ = io::copy(&mut input, &mut tx);
        let _ = tx.shutdown(Shutdown::Write);
    });
    io::copy(&mut upstream, &mut client)?;
    Ok(())
}

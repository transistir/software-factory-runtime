//! Relays TCP on the sandbox's own loopback to the broker's Unix socket, so a harness
//! that only speaks HTTP over TCP still reaches models through the broker alone. The
//! sandbox starts it as root before dropping to the worker's user, so the worker can
//! neither signal it nor bind its address (part 17, Freehand note).
//!
//! Usage: factory-forwarder <listen addr> <unix socket path>

use std::io::copy;
use std::net::{Shutdown, TcpListener};
use std::os::unix::net::UnixStream;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let [_, listen, socket] = args.as_slice() else {
        eprintln!("usage: factory-forwarder <listen addr> <unix socket path>");
        std::process::exit(2);
    };
    let listener = TcpListener::bind(listen).unwrap_or_else(|e| {
        eprintln!("factory-forwarder: bind {listen}: {e}");
        std::process::exit(1);
    });
    for tcp in listener.incoming().flatten() {
        let socket = socket.clone();
        std::thread::spawn(move || {
            let Ok(unix) = UnixStream::connect(&socket) else {
                return;
            };
            let (mut tcp_in, mut unix_out) = (tcp.try_clone().unwrap(), unix.try_clone().unwrap());
            let up = std::thread::spawn(move || {
                let _ = copy(&mut tcp_in, &mut unix_out);
                let _ = unix_out.shutdown(Shutdown::Write);
            });
            let (mut unix_in, mut tcp_out) = (unix, tcp);
            let _ = copy(&mut unix_in, &mut tcp_out);
            let _ = tcp_out.shutdown(Shutdown::Write);
            let _ = up.join();
        });
    }
}

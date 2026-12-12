// SPDX-License-Identifier: AGPL-3.0-or-later

//! A stateless counter-rate worker. One connection carries one authorized
//! query. Bind only in a private directory controlled by the operator.

use parseable_promql::serve_rank_worker;
use std::io;

#[cfg(unix)]
fn listen(path: &std::path::Path) -> io::Result<()> {
    use std::{
        fs,
        os::unix::{fs::PermissionsExt, net::UnixListener},
        sync::Arc,
        time::Duration,
    };
    let socket = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    let active = Arc::new(());
    for connection in socket.incoming() {
        let stream = connection?;
        // No unbounded request queue. A rejected connection makes the
        // coordinator fail the entire query.
        if Arc::strong_count(&active) > 8 {
            continue;
        }
        let permit = active.clone();
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        stream.set_write_timeout(Some(Duration::from_secs(30)))?;
        std::thread::Builder::new()
            .name("promql-rate".into())
            .spawn(move || {
                let _permit = permit;
                if let Err(e) = serve_rank_worker(&stream, &stream) {
                    eprintln!("{e}");
                }
            })?;
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    if let (Some(arg), None) = (args.next(), args.next()) {
        if arg == "--stdio" {
            return serve_rank_worker(io::stdin().lock(), io::stdout().lock())
                .map_err(io::Error::other);
        }
        #[cfg(unix)]
        if std::path::Path::new(&arg).is_absolute() {
            return listen(std::path::Path::new(&arg));
        }
    }
    Err(io::Error::other(
        "usage: parseable-promql-worker /absolute/path/to/worker.sock | --stdio",
    ))
}

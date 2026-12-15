//! The ACP stdio entry: the surface a stock ACP client drives. The handshake
//! is answered before a session exists; the workspace the client names in
//! session/new decides the session log, the sandbox, and the file tools, so
//! the runner is built once that request arrives. One connection hosts any
//! number of sessions, each routed by the id its frames name.

use std::error::Error;
use std::io::BufReader;
use std::io::stdin;
use std::io::stdout;

use houyicoder_service::acp::transport::spawn_transport;
use tokio::runtime::Builder;

mod connection;
mod fork;
mod session;

/// Run the ACP server over stdin and stdout until the client closes the
/// stream.
pub(crate) fn run_acp_stdio(
    project: Option<String>,
    model_override: Option<String>,
) -> Result<(), Box<dyn Error>> {
    // The server runs on a multi-thread runtime so the real provider (HTTP
    // calls) and the sandbox (subprocess spawns) have a runtime that can
    // handle blocking work and child reaping.
    let runtime = Builder::new_multi_thread().enable_all().build()?;
    runtime.block_on(async move {
        let transport = spawn_transport(BufReader::new(stdin()), stdout());
        connection::serve(transport, project, model_override).await
    })
}

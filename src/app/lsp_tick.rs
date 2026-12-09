//! The cancel of a request in flight ([`App::cancel_inflight`]). The tick
//! helpers (`Debounce`, `Retries`, `padded_lines`) are in `crate::lsp::requests`.

use super::App;
use crate::lsp::Inflight;

impl App {
    /// Cancel a request in flight at its server.
    pub(super) fn cancel_inflight(&self, req: Inflight) {
        if let Some(c) = self.lsp.clients.get(&req.server) {
            c.cancel(req.id);
        }
    }
}

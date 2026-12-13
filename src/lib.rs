//! Local gallery service and media synchronization.
//!
//! Keep the service alive while accessing its HTTP API. Pass the cookie only
//! to the returned loopback origin. Requests that change state also need an
//! Origin header matching the server.
//!
//! ```no_run
//! use grok_imagine_viewer::ServerLease;
//! use std::path::Path;
//!
//! fn open(data: &Path, gallery: &Path) -> Result<ServerLease, Box<dyn std::error::Error>> {
//!     let server = ServerLease::start(data, Some(gallery))?;
//!     let endpoint = server.url().join("api/library")?;
//!     let response = ureq::get(endpoint.as_str()).set("Cookie", &server.cookie()).call()?;
//!     assert_eq!(response.status(), 200);
//!     Ok(server)
//! }
//! ```
//!
//! Use [ServerLease::synchronize] with a complete manifest from your account.
//! [download::HttpBackend] handles public HTTPS media. Implement
//! [download::MediaSource] to supply media from an authenticated host.
#![recursion_limit = "256"]

mod backend;
pub mod download;

pub use backend::{LaunchError, ServerLease};

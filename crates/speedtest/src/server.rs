//! Everything that depends on whose servers we measure against. To move to another
//! service, describe it here and point [`DEFAULT`] at it.
//!
//! Any HTTP/1.1 server will do that sends back as many bytes as it is asked for and
//! accepts uploads of any content.

pub struct Server {
    /// Shown to the user.
    pub name: &'static str,
    pub host: &'static str,
    pub port: u16,
    pub tls: bool,
    /// Path of a `GET` that returns this many bytes.
    pub download: fn(bytes: u64) -> String,
    /// Path of a `POST` that accepts this many bytes.
    pub upload: fn(bytes: u64) -> String,
    /// Extra request header lines, each ending in `\r\n`; for an API key, for example.
    pub headers: &'static str,
    /// The largest request the server accepts. Uploads always use it, because each new one
    /// has to wait for the one before to be confirmed.
    pub request_bytes: u64,
}

pub const DEFAULT: &Server = &CLOUDFLARE;

/// The endpoints behind speed.cloudflare.com. Its documentation asks for a token, but
/// requests without one are served as of December 2026. Requests of 100 MB are refused, and
/// many tests in a row got downloads blocked (429) for an hour.
pub const CLOUDFLARE: Server = Server {
    name: "Cloudflare",
    host: "speed.cloudflare.com",
    port: 443,
    tls: true,
    download: |bytes| format!("/__down?bytes={bytes}"),
    upload: |bytes| format!("/__up?bytes={bytes}"),
    headers: "",
    request_bytes: 50_000_000,
};

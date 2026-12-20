# 0006: HTTPS through rustls, not the system's OpenSSL

Decided 2026-12-20, milestone 2.

## What

Betty's HTTP client (`reqwest`) is built with rustls, a TLS library written in Rust, and with the Mozilla root
certificates built in (`webpki-roots`), rather than with the system's OpenSSL.

## Why

Local servers are reached over plain HTTP, so TLS only matters for cloud APIs, which are optional. Building against
OpenSSL would make everyone who builds Betty install OpenSSL's development headers and `pkg-config` first, and the
right package names differ from one Linux distribution to the next; that is the most common reason a Rust program
fails to build on a fresh machine. rustls needs only the C compiler that Rust already needs.

## Cost

The built-in root certificates don't include a company's own certificate authority, so a cloud API reached through a
company proxy that inspects HTTPS will be refused. If someone needs that, the client can be taught to read extra
certificates from a file.

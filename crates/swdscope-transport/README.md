# swdscope-transport

Coalesced SWD probe, Mock, and serial transports with live-write safety guards
for [SwdScope](https://github.com/Harrison-1eo/SwdScope).

This crate implements the worker lifecycle, exclusive probe sessions, bounded
mailboxes, readback-verified tuning writes, and diagnostic counters used by the
desktop application and MCP server.

## Documentation

See the [SwdScope repository](https://github.com/Harrison-1eo/SwdScope) for
details, hardware notes, and the security model.

## License

Licensed under either of MIT or Apache-2.0, at your option. See the included
`LICENSE-MIT` and `LICENSE-APACHE` files.

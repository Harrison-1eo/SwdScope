# swdscope-elf

Bounded ELF/DWARF symbol parsing and debounced firmware hot-reload support for
[SwdScope](https://github.com/Harrison-1eo/SwdScope).

The parser turns embedded firmware debug information into bounded, typed
variable paths while classifying safe SRAM, flash, and peripheral regions.
Unsupported or malformed inputs fail closed or return explicit errors.

## Documentation

See the [SwdScope repository](https://github.com/Harrison-1eo/SwdScope) for the
supported DWARF features, examples, and security model.

## License

Licensed under either of MIT or Apache-2.0, at your option. See the included
`LICENSE-MIT` and `LICENSE-APACHE` files.

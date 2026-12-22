# Third-Party Notices

SwdScope is licensed under MIT OR Apache-2.0; see [LICENSE-MIT](LICENSE-MIT)
and [LICENSE-APACHE](LICENSE-APACHE). That license does not replace the
licenses of the third-party components listed below.

This file lists the locked third-party packages, deduplicates the common
license texts, and keeps package-specific copyright and other notices once
each. For an SPDX `OR` expression, SwdScope relies on an alternative covered
below; optional alternatives not listed here are not relied on. For `WITH`
exceptions, the plain `Apache-2.0` or `MIT` alternative is relied on instead.
The complete MPL-2.0 terms and the
serialport source offer are in [LICENSES/MPL-2.0.txt](LICENSES/MPL-2.0.txt)
and [LICENSES/SOURCE-OFFER.md](LICENSES/SOURCE-OFFER.md).

The package table and declared license expressions are checked against
`Cargo.lock` by `scripts/check_third_party_notices.py`. Update this file
when dependencies change.

Third-party packages: **561**. Attribution records: **264**.
An em dash in the Attribution column means the package notice had no separate
attribution text.

## Packages

| Package | Version | Declared license | Attribution |
|---|---:|---|---|
| `ab_glyph` | 0.2.33 | Apache-2.0 | — |
| `ab_glyph_rasterizer` | 0.1.10 | Apache-2.0 | — |
| `accesskit` | 0.25.2 | MIT OR Apache-2.0 | — |
| `accesskit_atspi_common` | 0.21.2 | MIT OR Apache-2.0 | — |
| `accesskit_consumer` | 0.39.3 | MIT OR Apache-2.0 | — |
| `accesskit_ios` | 0.3.0 | MIT OR Apache-2.0 | — |
| `accesskit_macos` | 0.27.3 | MIT OR Apache-2.0 | — |
| `accesskit_unix` | 0.24.2 | MIT OR Apache-2.0 | — |
| `accesskit_windows` | 0.35.3 | MIT OR Apache-2.0 | — |
| `accesskit_winit` | 0.34.3 | Apache-2.0 | — |
| `adler2` | 2.0.1 | 0BSD OR MIT OR Apache-2.0 | — |
| `ahash` | 0.8.17 | MIT OR Apache-2.0 | [A0095](#notice-a0095) |
| `aho-corasick` | 1.1.5 | Unlicense OR MIT | [A0096](#notice-a0096) |
| `allocator-api2` | 0.2.22 | MIT OR Apache-2.0 | — |
| `android-activity` | 0.6.1 | MIT OR Apache-2.0 | [A0009](#notice-a0009) |
| `android-properties` | 0.2.2 | MIT | [A0010](#notice-a0010) |
| `android_system_properties` | 0.1.7 | MIT OR Apache-2.0 | [A0062](#notice-a0062), [A0097](#notice-a0097) |
| `anstream` | 1.0.1 | MIT OR Apache-2.0 | [A0063](#notice-a0063), [A0098](#notice-a0098) |
| `anstyle` | 1.0.15 | MIT OR Apache-2.0 | [A0098](#notice-a0098) |
| `anstyle-parse` | 1.0.1 | MIT OR Apache-2.0 | [A0098](#notice-a0098) |
| `anstyle-query` | 1.1.6 | MIT OR Apache-2.0 | [A0098](#notice-a0098) |
| `anstyle-wincon` | 3.0.12 | MIT OR Apache-2.0 | [A0098](#notice-a0098) |
| `anyhow` | 1.0.105 | MIT OR Apache-2.0 | — |
| `arboard` | 3.7.0 | MIT OR Apache-2.0 | [A0204](#notice-a0204) |
| `arrayref` | 0.3.9 | BSD-2-Clause | [A0011](#notice-a0011) |
| `arrayvec` | 0.7.9 | MIT OR Apache-2.0 | [A0099](#notice-a0099) |
| `as-raw-xcb-connection` | 1.0.1 | MIT OR Apache-2.0 | [A0100](#notice-a0100) |
| `ash` | 0.38.0+1.3.281 | MIT OR Apache-2.0 | [A0064](#notice-a0064), [A0101](#notice-a0101) |
| `ashpd` | 0.11.1 | MIT | [A0012](#notice-a0012) |
| `async-broadcast` | 0.7.2 | MIT OR Apache-2.0 | [A0065](#notice-a0065), [A0102](#notice-a0102) |
| `async-channel` | 2.5.0 | Apache-2.0 OR MIT | — |
| `async-executor` | 1.14.1 | Apache-2.0 OR MIT | — |
| `async-fs` | 2.3.0 | Apache-2.0 OR MIT | — |
| `async-io` | 2.6.0 | Apache-2.0 OR MIT | — |
| `async-lock` | 3.5.0 | Apache-2.0 OR MIT | — |
| `async-net` | 2.0.0 | Apache-2.0 OR MIT | — |
| `async-process` | 2.6.0 | Apache-2.0 OR MIT | — |
| `async-recursion` | 1.2.0 | MIT OR Apache-2.0 | — |
| `async-signal` | 0.2.15 | Apache-2.0 OR MIT | — |
| `async-task` | 4.8.0 | Apache-2.0 OR MIT | — |
| `async-trait` | 0.1.92 | MIT OR Apache-2.0 | — |
| `atomic-waker` | 1.1.2 | Apache-2.0 OR MIT | [A0206](#notice-a0206) |
| `atspi` | 0.29.0 | Apache-2.0 OR MIT | [A0205](#notice-a0205) |
| `atspi-common` | 0.13.0 | Apache-2.0 OR MIT | [A0205](#notice-a0205) |
| `atspi-proxies` | 0.13.0 | Apache-2.0 OR MIT | [A0205](#notice-a0205) |
| `autocfg` | 1.5.2 | Apache-2.0 OR MIT | [A0103](#notice-a0103) |
| `base64` | 0.22.1 | MIT OR Apache-2.0 | [A0104](#notice-a0104) |
| `base64` | 0.23.1 | MIT OR Apache-2.0 | [A0105](#notice-a0105) |
| `basic-udev` | 0.1.3 | MIT OR Apache-2.0 | [A0232](#notice-a0232), [A0233](#notice-a0233) |
| `bincode` | 2.0.1 | MIT | [A0216](#notice-a0216) |
| `bincode_derive` | 2.0.1 | MIT | [A0216](#notice-a0216) |
| `bit-set` | 0.10.0 | Apache-2.0 OR MIT | [A0106](#notice-a0106) |
| `bit-vec` | 0.9.1 | Apache-2.0 OR MIT | [A0107](#notice-a0107) |
| `bitfield` | 0.19.5 | MIT OR Apache-2.0 | [A0108](#notice-a0108) |
| `bitfield-macros` | 0.19.5 | MIT OR Apache-2.0 | [A0108](#notice-a0108) |
| `bitflags` | 1.3.2 | MIT/Apache-2.0 | [A0109](#notice-a0109) |
| `bitflags` | 2.13.2 | MIT OR Apache-2.0 | [A0109](#notice-a0109) |
| `bitvec` | 1.1.1 | MIT | [A0220](#notice-a0220) |
| `block2` | 0.5.1 | MIT | [A0234](#notice-a0234) |
| `block2` | 0.6.2 | MIT | [A0235](#notice-a0235), [A0236](#notice-a0236), [A0237](#notice-a0237) |
| `blocking` | 1.7.0 | Apache-2.0 OR MIT | — |
| `bs58` | 0.5.1 | MIT/Apache-2.0 | [A0110](#notice-a0110) |
| `bumpalo` | 3.20.4 | MIT OR Apache-2.0 | [A0111](#notice-a0111) |
| `bytemuck` | 1.25.2 | Zlib OR Apache-2.0 OR MIT | [A0112](#notice-a0112), [A0210](#notice-a0210) |
| `bytemuck_derive` | 1.12.1 | Zlib OR Apache-2.0 OR MIT | [A0112](#notice-a0112), [A0210](#notice-a0210) |
| `byteorder` | 1.5.1 | Unlicense OR MIT | [A0096](#notice-a0096) |
| `byteorder-lite` | 0.1.0 | Unlicense OR MIT | [A0096](#notice-a0096) |
| `bytes` | 1.12.2 | MIT | [A0013](#notice-a0013) |
| `calloop` | 0.13.0 | MIT | [A0221](#notice-a0221) |
| `calloop` | 0.14.5 | MIT | [A0221](#notice-a0221) |
| `calloop-wayland-source` | 0.3.0 | MIT | [A0056](#notice-a0056) |
| `calloop-wayland-source` | 0.4.2 | MIT | [A0056](#notice-a0056) |
| `cc` | 1.14.0 | MIT OR Apache-2.0 | [A0113](#notice-a0113) |
| `cfg-if` | 1.0.5 | MIT OR Apache-2.0 | [A0113](#notice-a0113) |
| `cfg_aliases` | 0.2.2 | MIT | [A0014](#notice-a0014), [A0250](#notice-a0250) |
| `cgl` | 0.3.2 | MIT / Apache-2.0 | [A0001](#notice-a0001), [A0114](#notice-a0114) |
| `chrono` | 0.4.46 | MIT OR Apache-2.0 | [A0222](#notice-a0222) |
| `clap` | 4.6.10 | MIT OR Apache-2.0 | [A0063](#notice-a0063), [A0098](#notice-a0098) |
| `clap_builder` | 4.6.10 | MIT OR Apache-2.0 | [A0063](#notice-a0063), [A0098](#notice-a0098) |
| `clap_derive` | 4.6.9 | MIT OR Apache-2.0 | [A0063](#notice-a0063), [A0098](#notice-a0098) |
| `clap_lex` | 1.1.2 | MIT OR Apache-2.0 | [A0063](#notice-a0063), [A0098](#notice-a0098) |
| `clipboard-win` | 5.5.0 | BSL-1.0 | — |
| `cobs` | 0.5.1 | MIT OR Apache-2.0 | [A0115](#notice-a0115) |
| `codespan-reporting` | 0.13.1 | Apache-2.0 | — |
| `color` | 0.3.3 | Apache-2.0 OR MIT | — |
| `colorchoice` | 1.0.6 | MIT OR Apache-2.0 | [A0098](#notice-a0098) |
| `concurrent-queue` | 2.5.0 | Apache-2.0 OR MIT | — |
| `core-foundation` | 0.10.1 | MIT OR Apache-2.0 | [A0114](#notice-a0114) |
| `core-foundation` | 0.9.4 | MIT OR Apache-2.0 | [A0114](#notice-a0114) |
| `core-foundation-sys` | 0.8.7 | MIT OR Apache-2.0 | [A0114](#notice-a0114) |
| `core-graphics` | 0.23.2 | MIT OR Apache-2.0 | [A0001](#notice-a0001), [A0114](#notice-a0114) |
| `core-graphics-types` | 0.1.3 | MIT OR Apache-2.0 | [A0114](#notice-a0114) |
| `crc32fast` | 1.5.6 | MIT OR Apache-2.0 | [A0116](#notice-a0116) |
| `crossbeam-channel` | 0.5.17 | MIT OR Apache-2.0 | [A0117](#notice-a0117), [A0207](#notice-a0207) |
| `crossbeam-utils` | 0.8.23 | MIT OR Apache-2.0 | [A0117](#notice-a0117) |
| `crunchy` | 0.2.4 | MIT | [A0015](#notice-a0015) |
| `cursor-icon` | 1.2.0 | MIT OR Apache-2.0 OR Zlib | [A0066](#notice-a0066), [A0056](#notice-a0056) |
| `deranged` | 0.5.9 | MIT OR Apache-2.0 | [A0088](#notice-a0088), [A0118](#notice-a0118) |
| `dispatch` | 0.2.0 | MIT | [A0234](#notice-a0234), [A0238](#notice-a0238) |
| `dispatch2` | 0.3.1 | Zlib OR Apache-2.0 OR MIT | [A0239](#notice-a0239), [A0236](#notice-a0236), [A0237](#notice-a0237) |
| `displaydoc` | 0.2.7 | MIT OR Apache-2.0 | — |
| `dlib` | 0.5.3 | MIT | [A0223](#notice-a0223) |
| `docsplay` | 0.1.3 | MIT OR Apache-2.0 | — |
| `docsplay-macros` | 0.1.2 | MIT OR Apache-2.0 | — |
| `document-features` | 0.2.12 | MIT OR Apache-2.0 | [A0119](#notice-a0119) |
| `downcast-rs` | 1.2.1 | MIT/Apache-2.0 | [A0120](#notice-a0120) |
| `dpi` | 0.1.2 | Apache-2.0 AND MIT | [A0094](#notice-a0094) |
| `dunce` | 1.0.5 | CC0-1.0 OR MIT-0 OR Apache-2.0 | — |
| `ecolor` | 0.38.1 | MIT OR Apache-2.0 | [A0240](#notice-a0240) |
| `eframe` | 0.38.1 | MIT OR Apache-2.0 | [A0240](#notice-a0240) |
| `egui` | 0.38.1 | MIT OR Apache-2.0 | [A0240](#notice-a0240) |
| `egui-wgpu` | 0.38.1 | MIT OR Apache-2.0 | [A0240](#notice-a0240) |
| `egui-winit` | 0.38.1 | MIT OR Apache-2.0 | [A0240](#notice-a0240) |
| `egui_glow` | 0.38.1 | MIT OR Apache-2.0 | [A0240](#notice-a0240) |
| `egui_plot` | 0.39.0 | MIT OR Apache-2.0 | — |
| `egui_system_font_provider` | 0.38.1 | MIT OR Apache-2.0 | [A0240](#notice-a0240) |
| `egui_tiles` | 0.19.0 | MIT OR Apache-2.0 | [A0241](#notice-a0241) |
| `either` | 1.19.0 | MIT OR Apache-2.0 | [A0121](#notice-a0121) |
| `emath` | 0.38.1 | MIT OR Apache-2.0 | [A0240](#notice-a0240) |
| `endi` | 1.1.1 | MIT | — |
| `enumflags2` | 0.7.12 | MIT OR Apache-2.0 | [A0067](#notice-a0067), [A0122](#notice-a0122) |
| `enumflags2_derive` | 0.7.12 | MIT OR Apache-2.0 | [A0068](#notice-a0068), [A0123](#notice-a0123) |
| `enumn` | 0.1.14 | MIT OR Apache-2.0 | — |
| `epaint` | 0.38.1 | MIT OR Apache-2.0 | [A0240](#notice-a0240) |
| `epaint_default_fonts` | 0.38.1 | (MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0 | [A0255](#notice-a0255), [A0256](#notice-a0256), [A0257](#notice-a0257), [A0240](#notice-a0240) |
| `equivalent` | 1.0.3 | Apache-2.0 OR MIT | [A0124](#notice-a0124) |
| `errno` | 0.3.15 | MIT OR Apache-2.0 | [A0125](#notice-a0125) |
| `error-code` | 3.4.0 | BSL-1.0 | — |
| `euclid` | 0.22.14 | MIT OR Apache-2.0 | [A0001](#notice-a0001), [A0114](#notice-a0114) |
| `event-listener` | 5.4.2 | Apache-2.0 OR MIT | — |
| `event-listener-strategy` | 0.5.4 | Apache-2.0 OR MIT | — |
| `fallible-iterator` | 0.3.0 | MIT/Apache-2.0 | [A0126](#notice-a0126) |
| `fastrand` | 2.5.0 | Apache-2.0 OR MIT | — |
| `fax` | 0.2.7 | MIT | [A0016](#notice-a0016) |
| `fdeflate` | 0.3.7 | MIT OR Apache-2.0 | — |
| `fearless_simd` | 1.3.0 | Apache-2.0 OR MIT | [A0127](#notice-a0127) |
| `fearless_simd_macros` | 0.1.0 | Apache-2.0 OR MIT | [A0128](#notice-a0128) |
| `find-msvc-tools` | 0.1.18 | MIT OR Apache-2.0 | [A0113](#notice-a0113) |
| `fixedbitset` | 0.5.9 | MIT OR Apache-2.0 | [A0129](#notice-a0129) |
| `flate2` | 1.1.11 | MIT OR Apache-2.0 | [A0130](#notice-a0130) |
| `foldhash` | 0.1.5 | Zlib | [A0017](#notice-a0017) |
| `foldhash` | 0.2.0 | Zlib | [A0017](#notice-a0017) |
| `font-types` | 0.12.7 | MIT OR Apache-2.0 | [A0069](#notice-a0069), [A0131](#notice-a0131) |
| `fontique` | 0.13.0 | Apache-2.0 OR MIT | [A0132](#notice-a0132) |
| `foreign-types` | 0.5.0 | MIT/Apache-2.0 | [A0133](#notice-a0133) |
| `foreign-types-macros` | 0.2.4 | MIT/Apache-2.0 | [A0133](#notice-a0133) |
| `foreign-types-shared` | 0.3.1 | MIT/Apache-2.0 | [A0133](#notice-a0133) |
| `form_urlencoded` | 1.2.3 | MIT OR Apache-2.0 | [A0134](#notice-a0134) |
| `funty` | 2.0.0 | MIT | [A0224](#notice-a0224) |
| `futures-channel` | 0.3.34 | MIT OR Apache-2.0 | [A0070](#notice-a0070) |
| `futures-core` | 0.3.34 | MIT OR Apache-2.0 | [A0070](#notice-a0070) |
| `futures-io` | 0.3.34 | MIT OR Apache-2.0 | [A0070](#notice-a0070) |
| `futures-lite` | 2.7.0 | Apache-2.0 OR MIT | [A0206](#notice-a0206) |
| `futures-macro` | 0.3.34 | MIT OR Apache-2.0 | [A0070](#notice-a0070) |
| `futures-task` | 0.3.34 | MIT OR Apache-2.0 | [A0070](#notice-a0070) |
| `futures-util` | 0.3.34 | MIT OR Apache-2.0 | [A0070](#notice-a0070) |
| `gethostname` | 1.1.0 | Apache-2.0 | — |
| `getrandom` | 0.3.4 | MIT OR Apache-2.0 | [A0135](#notice-a0135) |
| `getrandom` | 0.4.4 | MIT OR Apache-2.0 | [A0136](#notice-a0136) |
| `gimli` | 0.31.1 | MIT OR Apache-2.0 | [A0137](#notice-a0137) |
| `gl_generator` | 0.14.0 | Apache-2.0 | — |
| `glifo` | 0.5.0 | Apache-2.0 OR MIT | [A0138](#notice-a0138) |
| `glow` | 0.17.0 | MIT OR Apache-2.0 OR Zlib | — |
| `glutin` | 0.32.3 | Apache-2.0 | [A0018](#notice-a0018) |
| `glutin-winit` | 0.5.0 | MIT | [A0019](#notice-a0019) |
| `glutin_egl_sys` | 0.7.1 | Apache-2.0 | [A0018](#notice-a0018) |
| `glutin_glx_sys` | 0.6.1 | Apache-2.0 | [A0018](#notice-a0018) |
| `glutin_wgl_sys` | 0.6.1 | Apache-2.0 | [A0018](#notice-a0018) |
| `gpu-allocator` | 0.28.0 | MIT OR Apache-2.0 | [A0071](#notice-a0071), [A0139](#notice-a0139) |
| `guillotiere` | 0.7.0 | MIT/Apache-2.0 | [A0072](#notice-a0072), [A0140](#notice-a0140) |
| `half` | 2.7.1 | MIT OR Apache-2.0 | — |
| `harfrust` | 0.15.0 | MIT | [A0020](#notice-a0020) |
| `hash32` | 0.3.1 | MIT OR Apache-2.0 | [A0141](#notice-a0141) |
| `hashbrown` | 0.15.5 | MIT OR Apache-2.0 | [A0142](#notice-a0142) |
| `hashbrown` | 0.16.1 | MIT OR Apache-2.0 | [A0142](#notice-a0142) |
| `hashbrown` | 0.17.2 | MIT OR Apache-2.0 | [A0142](#notice-a0142) |
| `heapless` | 0.9.4 | MIT OR Apache-2.0 | [A0143](#notice-a0143) |
| `heck` | 0.5.0 | MIT OR Apache-2.0 | [A0137](#notice-a0137) |
| `hermit-abi` | 0.5.3 | MIT OR Apache-2.0 | — |
| `hex` | 0.4.3 | MIT OR Apache-2.0 | [A0144](#notice-a0144) |
| `hidapi` | 2.6.7 | MIT | [A0225](#notice-a0225), [A0252](#notice-a0252), [A0253](#notice-a0253), [A0254](#notice-a0254) |
| `icu_collections` | 2.4.0 | Unicode-3.0 | [A0021](#notice-a0021) |
| `icu_locale_core` | 2.4.0 | Unicode-3.0 | [A0021](#notice-a0021) |
| `icu_normalizer` | 2.4.0 | Unicode-3.0 | [A0021](#notice-a0021) |
| `icu_normalizer_data` | 2.4.0 | Unicode-3.0 | [A0021](#notice-a0021) |
| `icu_properties` | 2.4.0 | Unicode-3.0 | [A0021](#notice-a0021) |
| `icu_properties_data` | 2.4.0 | Unicode-3.0 | [A0021](#notice-a0021) |
| `icu_provider` | 2.4.0 | Unicode-3.0 | [A0021](#notice-a0021) |
| `idna` | 1.1.0 | MIT OR Apache-2.0 | [A0145](#notice-a0145) |
| `idna_adapter` | 1.2.2 | Apache-2.0 OR MIT | [A0146](#notice-a0146) |
| `ihex` | 3.0.0 | MIT OR Apache-2.0 | [A0003](#notice-a0003), [A0147](#notice-a0147) |
| `image` | 0.25.10 | MIT OR Apache-2.0 | — |
| `indexmap` | 2.15.0 | Apache-2.0 OR MIT | [A0148](#notice-a0148) |
| `inotify` | 0.11.5 | ISC | [A0022](#notice-a0022) |
| `inotify-sys` | 0.1.8 | ISC | [A0022](#notice-a0022) |
| `io-kit-sys` | 0.4.1 | MIT / Apache-2.0 | [A0073](#notice-a0073) |
| `io-kit-sys` | 0.5.0 | MIT OR Apache-2.0 | [A0073](#notice-a0073) |
| `is_terminal_polyfill` | 1.70.2 | MIT OR Apache-2.0 | [A0098](#notice-a0098) |
| `itertools` | 0.14.0 | MIT OR Apache-2.0 | [A0121](#notice-a0121) |
| `itertools` | 0.15.0 | MIT OR Apache-2.0 | [A0121](#notice-a0121) |
| `itoa` | 1.0.19 | MIT OR Apache-2.0 | — |
| `jep106` | 0.3.0 | MIT OR Apache-2.0 | [A0149](#notice-a0149) |
| `jiff` | 0.2.46 | Unlicense OR MIT | [A0096](#notice-a0096) |
| `jiff` | 1.1.1 | Unlicense OR MIT | [A0096](#notice-a0096) |
| `jiff-core` | 0.1.8 | Unlicense OR MIT | [A0096](#notice-a0096) |
| `jiff-core` | 1.1.1 | Unlicense OR MIT | [A0096](#notice-a0096) |
| `jiff-static` | 0.2.46 | Unlicense OR MIT | [A0096](#notice-a0096) |
| `jiff-static` | 1.1.1 | Unlicense OR MIT | [A0096](#notice-a0096) |
| `jni` | 0.22.5 | MIT OR Apache-2.0 | [A0242](#notice-a0242) |
| `jni-macros` | 0.22.5 | MIT OR Apache-2.0 | [A0242](#notice-a0242) |
| `jni-sys` | 0.3.1 | MIT OR Apache-2.0 | [A0150](#notice-a0150) |
| `jni-sys` | 0.4.1 | MIT OR Apache-2.0 | [A0150](#notice-a0150) |
| `jni-sys-macros` | 0.4.1 | MIT OR Apache-2.0 | [A0150](#notice-a0150) |
| `jobserver` | 0.1.36 | MIT OR Apache-2.0 | [A0113](#notice-a0113) |
| `js-sys` | 0.3.107 | MIT OR Apache-2.0 | [A0113](#notice-a0113) |
| `khronos-egl` | 6.0.0 | MIT/Apache-2.0 | — |
| `khronos_api` | 3.1.0 | Apache-2.0 | — |
| `kqueue` | 1.2.1 | MIT | [A0023](#notice-a0023) |
| `kqueue-sys` | 1.1.2 | MIT | [A0023](#notice-a0023) |
| `kurbo` | 0.13.1 | Apache-2.0 OR MIT | [A0127](#notice-a0127) |
| `lazy_static` | 1.5.1 | MIT OR Apache-2.0 | — |
| `libc` | 0.2.191 | MIT OR Apache-2.0 | [A0151](#notice-a0151) |
| `libloading` | 0.8.9 | ISC | [A0024](#notice-a0024) |
| `libm` | 0.2.16 | MIT | [A0226](#notice-a0226) |
| `libredox` | 0.1.25 | MIT | [A0025](#notice-a0025) |
| `libudev` | 0.3.0 | MIT | [A0026](#notice-a0026) |
| `libudev-sys` | 0.1.4 | MIT | [A0026](#notice-a0026) |
| `libyaml-rs` | 0.3.0 | MIT | — |
| `linebender_resource_handle` | 0.1.1 | Apache-2.0 OR MIT | — |
| `linux-raw-sys` | 0.12.1 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | [A0004](#notice-a0004), [A0090](#notice-a0090) |
| `linux-raw-sys` | 0.4.15 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | [A0004](#notice-a0004), [A0090](#notice-a0090) |
| `litemap` | 0.8.3 | Unicode-3.0 | [A0021](#notice-a0021) |
| `litrs` | 1.1.0 | MIT OR Apache-2.0 | [A0152](#notice-a0152) |
| `lock_api` | 0.4.14 | MIT OR Apache-2.0 | [A0153](#notice-a0153) |
| `log` | 0.4.35 | MIT OR Apache-2.0 | [A0109](#notice-a0109) |
| `mach2` | 0.4.3 | BSD-2-Clause OR MIT OR Apache-2.0 | [A0091](#notice-a0091), [A0154](#notice-a0154) |
| `mach2` | 0.5.0 | BSD-2-Clause OR MIT OR Apache-2.0 | [A0091](#notice-a0091), [A0154](#notice-a0154) |
| `matchers` | 0.2.0 | MIT | [A0027](#notice-a0027) |
| `memchr` | 2.8.4 | Unlicense OR MIT | [A0096](#notice-a0096) |
| `memmap2` | 0.9.12 | MIT OR Apache-2.0 | [A0074](#notice-a0074), [A0155](#notice-a0155) |
| `memoffset` | 0.9.1 | MIT | [A0028](#notice-a0028) |
| `miniz_oxide` | 0.8.9 | MIT OR Zlib OR Apache-2.0 | [A0029](#notice-a0029), [A0212](#notice-a0212) |
| `miniz_oxide` | 0.9.1 | MIT OR Zlib OR Apache-2.0 | [A0029](#notice-a0029), [A0212](#notice-a0212) |
| `mio` | 1.2.6 | MIT | [A0030](#notice-a0030) |
| `moxcms` | 0.8.2 | BSD-3-Clause OR Apache-2.0 | [A0087](#notice-a0087), [A0217](#notice-a0217) |
| `naga` | 30.0.2 | MIT OR Apache-2.0 | [A0214](#notice-a0214) |
| `naga-types` | 30.0.2 | MIT OR Apache-2.0 | [A0214](#notice-a0214) |
| `ndk` | 0.9.0 | MIT OR Apache-2.0 | — |
| `ndk-context` | 0.1.1 | MIT OR Apache-2.0 | — |
| `ndk-sys` | 0.6.0+11769913 | MIT OR Apache-2.0 | — |
| `nix` | 0.26.4 | MIT | [A0031](#notice-a0031) |
| `nix` | 0.30.1 | MIT | [A0031](#notice-a0031) |
| `nix` | 0.31.4 | MIT | [A0031](#notice-a0031) |
| `nohash-hasher` | 0.2.0 | Apache-2.0 OR MIT | [A0156](#notice-a0156) |
| `nom` | 8.0.0 | MIT | [A0032](#notice-a0032) |
| `notify` | 8.2.2 | CC0-1.0 | — |
| `notify-types` | 2.3.1 | MIT OR Apache-2.0 | [A0075](#notice-a0075), [A0157](#notice-a0157) |
| `nu-ansi-term` | 0.50.3 | MIT | [A0033](#notice-a0033) |
| `num-complex` | 0.4.6 | MIT OR Apache-2.0 | [A0109](#notice-a0109) |
| `num-conv` | 0.2.2 | MIT OR Apache-2.0 | [A0158](#notice-a0158) |
| `num-integer` | 0.1.47 | MIT OR Apache-2.0 | [A0109](#notice-a0109) |
| `num-traits` | 0.2.19 | MIT OR Apache-2.0 | [A0109](#notice-a0109) |
| `num_enum` | 0.7.6 | BSD-3-Clause OR MIT OR Apache-2.0 | [A0092](#notice-a0092) |
| `num_enum_derive` | 0.7.6 | BSD-3-Clause OR MIT OR Apache-2.0 | [A0092](#notice-a0092) |
| `nusb` | 0.2.9 | Apache-2.0 OR MIT | — |
| `objc-sys` | 0.3.5 | MIT | [A0234](#notice-a0234) |
| `objc2` | 0.5.3 | MIT | [A0234](#notice-a0234) |
| `objc2` | 0.6.5 | MIT | [A0235](#notice-a0235), [A0236](#notice-a0236), [A0237](#notice-a0237) |
| `objc2-app-kit` | 0.2.2 | MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-app-kit` | 0.3.2 | Zlib OR Apache-2.0 OR MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-cloud-kit` | 0.2.2 | MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-contacts` | 0.2.2 | MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-core-data` | 0.2.2 | MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-core-foundation` | 0.3.2 | Zlib OR Apache-2.0 OR MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-core-graphics` | 0.3.2 | Zlib OR Apache-2.0 OR MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-core-image` | 0.2.2 | MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-core-location` | 0.2.2 | MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-core-services` | 0.3.2 | Zlib OR Apache-2.0 OR MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-core-text` | 0.3.2 | Zlib OR Apache-2.0 OR MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-encode` | 4.1.0 | MIT | [A0235](#notice-a0235), [A0236](#notice-a0236), [A0237](#notice-a0237) |
| `objc2-foundation` | 0.2.2 | MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-foundation` | 0.3.2 | MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-io-surface` | 0.3.2 | Zlib OR Apache-2.0 OR MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-link-presentation` | 0.2.2 | MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-metal` | 0.2.2 | MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-metal` | 0.3.2 | Zlib OR Apache-2.0 OR MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-quartz-core` | 0.2.2 | MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-quartz-core` | 0.3.2 | Zlib OR Apache-2.0 OR MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-symbols` | 0.2.2 | MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-ui-kit` | 0.2.2 | MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-ui-kit` | 0.3.2 | Zlib OR Apache-2.0 OR MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-uniform-type-identifiers` | 0.2.2 | MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `objc2-user-notifications` | 0.2.2 | MIT | [A0243](#notice-a0243), [A0244](#notice-a0244), [A0237](#notice-a0237) |
| `object` | 0.39.1 | Apache-2.0 OR MIT | [A0159](#notice-a0159) |
| `object` | 0.41.1 | Apache-2.0 OR MIT | [A0159](#notice-a0159) |
| `once_cell` | 1.21.4 | MIT OR Apache-2.0 | — |
| `once_cell_polyfill` | 1.70.2 | MIT OR Apache-2.0 | [A0098](#notice-a0098) |
| `orbclient` | 0.3.55 | MIT | [A0034](#notice-a0034) |
| `ordered-float` | 5.5.1 | MIT | [A0160](#notice-a0160) |
| `ordered-stream` | 0.2.0 | MIT OR Apache-2.0 | — |
| `os_pipe` | 1.2.4 | MIT | — |
| `owned_ttf_parser` | 0.25.3 | Apache-2.0 | — |
| `parking` | 2.2.1 | Apache-2.0 OR MIT | [A0208](#notice-a0208) |
| `parking_lot` | 0.12.5 | MIT OR Apache-2.0 | [A0153](#notice-a0153) |
| `parking_lot_core` | 0.9.12 | MIT OR Apache-2.0 | [A0153](#notice-a0153) |
| `parlance` | 0.1.2 | Apache-2.0 OR MIT | [A0161](#notice-a0161) |
| `peniko` | 0.6.1 | Apache-2.0 OR MIT | [A0127](#notice-a0127) |
| `percent-encoding` | 2.3.2 | MIT OR Apache-2.0 | [A0145](#notice-a0145) |
| `petgraph` | 0.8.3 | MIT OR Apache-2.0 | [A0121](#notice-a0121), [A0251](#notice-a0251) |
| `phf` | 0.14.0 | MIT | [A0035](#notice-a0035) |
| `phf_generator` | 0.14.0 | MIT | [A0035](#notice-a0035) |
| `phf_macros` | 0.14.0 | MIT | [A0035](#notice-a0035) |
| `phf_shared` | 0.14.0 | MIT | [A0035](#notice-a0035) |
| `pin-project` | 1.2.0 | Apache-2.0 OR MIT | — |
| `pin-project-internal` | 1.2.0 | Apache-2.0 OR MIT | — |
| `pin-project-lite` | 0.2.19 | Apache-2.0 OR MIT | — |
| `piper` | 0.2.5 | MIT OR Apache-2.0 | — |
| `pkg-config` | 0.3.34 | MIT OR Apache-2.0 | [A0113](#notice-a0113) |
| `plain` | 0.2.3 | MIT/Apache-2.0 | [A0162](#notice-a0162) |
| `png` | 0.18.1 | MIT OR Apache-2.0 | [A0163](#notice-a0163) |
| `poll-promise` | 0.3.0 | MIT OR Apache-2.0 | [A0164](#notice-a0164) |
| `polling` | 3.12.0 | Apache-2.0 OR MIT | — |
| `pollster` | 0.4.0 | Apache-2.0/MIT | [A0165](#notice-a0165) |
| `pollster` | 1.0.3 | MIT OR Apache-2.0 | [A0165](#notice-a0165) |
| `polycool` | 0.4.0 | MIT OR Apache-2.0 | [A0127](#notice-a0127) |
| `portable-atomic` | 1.15.0 | Apache-2.0 OR MIT | — |
| `portable-atomic-util` | 0.2.8 | Apache-2.0 OR MIT | — |
| `potential_utf` | 0.1.6 | Unicode-3.0 | [A0021](#notice-a0021) |
| `powerfmt` | 0.2.1 | MIT OR Apache-2.0 | [A0089](#notice-a0089), [A0166](#notice-a0166) |
| `ppv-lite86` | 0.2.21 | MIT OR Apache-2.0 | [A0076](#notice-a0076), [A0167](#notice-a0167) |
| `presser` | 0.3.1 | MIT OR Apache-2.0 | [A0164](#notice-a0164) |
| `primal-check` | 0.3.4 | MIT OR Apache-2.0 | [A0168](#notice-a0168) |
| `probe-rs` | 0.32.0 | MIT OR Apache-2.0 | [A0245](#notice-a0245) |
| `probe-rs-target` | 0.32.0 | MIT OR Apache-2.0 | [A0245](#notice-a0245) |
| `proc-macro-crate` | 3.5.0 | MIT OR Apache-2.0 | — |
| `proc-macro2` | 1.0.107 | MIT OR Apache-2.0 | — |
| `profiling` | 1.0.18 | MIT OR Apache-2.0 | [A0246](#notice-a0246) |
| `prost` | 0.13.5 | Apache-2.0 | — |
| `prost-derive` | 0.13.5 | Apache-2.0 | — |
| `pxfm` | 0.2.2 | BSD-3-Clause OR Apache-2.0 | [A0087](#notice-a0087), [A0217](#notice-a0217) |
| `quick-error` | 2.0.1 | MIT/Apache-2.0 | [A0169](#notice-a0169) |
| `quick-xml` | 0.41.0 | MIT | [A0202](#notice-a0202) |
| `quote` | 1.0.47 | MIT OR Apache-2.0 | — |
| `r-efi` | 5.3.0 | MIT OR Apache-2.0 OR LGPL-2.1-or-later | [A0247](#notice-a0247) |
| `r-efi` | 7.2.0 | MIT OR Apache-2.0 OR LGPL-2.1-or-later | [A0248](#notice-a0248) |
| `radium` | 0.7.0 | MIT | [A0227](#notice-a0227) |
| `rand` | 0.9.5 | MIT OR Apache-2.0 | [A0005](#notice-a0005), [A0170](#notice-a0170) |
| `rand_chacha` | 0.9.0 | MIT OR Apache-2.0 | [A0005](#notice-a0005), [A0170](#notice-a0170) |
| `rand_core` | 0.9.5 | MIT OR Apache-2.0 | [A0005](#notice-a0005), [A0077](#notice-a0077), [A0170](#notice-a0170) |
| `range-alloc` | 0.1.5 | MIT OR Apache-2.0 | [A0215](#notice-a0215) |
| `raw-window-handle` | 0.6.2 | MIT OR Apache-2.0 OR Zlib | [A0203](#notice-a0203), [A0213](#notice-a0213) |
| `raw-window-metal` | 1.1.0 | MIT OR Apache-2.0 | — |
| `read-fonts` | 0.46.0 | MIT OR Apache-2.0 | [A0069](#notice-a0069), [A0131](#notice-a0131) |
| `redox_syscall` | 0.4.1 | MIT | [A0036](#notice-a0036) |
| `redox_syscall` | 0.5.18 | MIT | [A0036](#notice-a0036) |
| `redox_syscall` | 0.9.5 | MIT | [A0036](#notice-a0036) |
| `regex-automata` | 0.4.19 | MIT OR Apache-2.0 | [A0109](#notice-a0109) |
| `regex-syntax` | 0.8.12 | MIT OR Apache-2.0 | [A0109](#notice-a0109), [A0263](#notice-a0263) |
| `renderdoc-sys` | 1.1.0 | MIT OR Apache-2.0 | [A0171](#notice-a0171) |
| `rfd` | 0.15.4 | MIT | [A0037](#notice-a0037) |
| `rmp` | 0.8.15 | MIT | [A0038](#notice-a0038) |
| `rmp-serde` | 1.3.1 | MIT | [A0038](#notice-a0038) |
| `ron` | 0.12.3 | MIT OR Apache-2.0 | [A0172](#notice-a0172) |
| `roxmltree` | 0.21.3 | MIT OR Apache-2.0 | [A0173](#notice-a0173) |
| `rustc-hash` | 1.1.0 | Apache-2.0/MIT | — |
| `rustc-hash` | 2.1.5 | Apache-2.0 OR MIT | — |
| `rustc_version` | 0.4.1 | MIT OR Apache-2.0 | [A0153](#notice-a0153) |
| `rustfft` | 6.4.1 | MIT OR Apache-2.0 | [A0174](#notice-a0174) |
| `rustix` | 0.38.44 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | [A0006](#notice-a0006), [A0090](#notice-a0090) |
| `rustix` | 1.1.6 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | [A0006](#notice-a0006), [A0090](#notice-a0090) |
| `rustversion` | 1.0.23 | MIT OR Apache-2.0 | — |
| `ruzstd` | 0.9.1 | MIT | [A0039](#notice-a0039) |
| `ryu` | 1.0.23 | Apache-2.0 OR BSL-1.0 | — |
| `same-file` | 1.0.6 | Unlicense/MIT | [A0175](#notice-a0175) |
| `scoped-tls` | 1.0.1 | MIT/Apache-2.0 | [A0113](#notice-a0113) |
| `scopeguard` | 1.2.0 | MIT OR Apache-2.0 | [A0176](#notice-a0176) |
| `scroll` | 0.13.0 | MIT | [A0040](#notice-a0040) |
| `sctk-adwaita` | 0.10.1 | MIT | [A0037](#notice-a0037) |
| `self_cell` | 1.3.0 | Apache-2.0 OR GPL-2.0-only | — |
| `semver` | 1.0.28 | MIT OR Apache-2.0 | — |
| `send_wrapper` | 0.6.0 | MIT/Apache-2.0 | — |
| `serde` | 1.0.230 | MIT OR Apache-2.0 | — |
| `serde_core` | 1.0.230 | MIT OR Apache-2.0 | — |
| `serde_derive` | 1.0.230 | MIT OR Apache-2.0 | — |
| `serde_json` | 1.0.157 | MIT OR Apache-2.0 | — |
| `serde_repr` | 0.1.21 | MIT OR Apache-2.0 | — |
| `serde_with` | 3.25.0 | MIT OR Apache-2.0 | [A0121](#notice-a0121) |
| `serialport` | 4.10.1 | MPL-2.0 | [A0228](#notice-a0228) |
| `sharded-slab` | 0.1.7 | MIT | [A0027](#notice-a0027) |
| `shlex` | 2.0.1 | MIT OR Apache-2.0 | [A0078](#notice-a0078), [A0177](#notice-a0177) |
| `signal-hook-registry` | 1.4.9 | MIT OR Apache-2.0 | [A0178](#notice-a0178) |
| `simd-adler32` | 0.3.10 | MIT | [A0218](#notice-a0218) |
| `simd_cesu8` | 1.2.1 | Apache-2.0 OR MIT | — |
| `simdutf8` | 0.1.5 | MIT OR Apache-2.0 | — |
| `siphasher` | 1.0.5 | MIT OR Apache-2.0 | [A0002](#notice-a0002) |
| `skrifa` | 0.49.0 | MIT OR Apache-2.0 | [A0069](#notice-a0069), [A0131](#notice-a0131) |
| `slab` | 0.4.12 | MIT | [A0041](#notice-a0041) |
| `slotmap` | 1.1.1 | Zlib | [A0042](#notice-a0042) |
| `smallvec` | 1.16.6 | MIT OR Apache-2.0 | [A0179](#notice-a0179) |
| `smithay-client-toolkit` | 0.19.2 | MIT | [A0221](#notice-a0221) |
| `smithay-client-toolkit` | 0.20.0 | MIT | [A0221](#notice-a0221) |
| `smithay-clipboard` | 0.7.3 | MIT | [A0043](#notice-a0043) |
| `smol_str` | 0.2.2 | MIT OR Apache-2.0 | — |
| `spirv` | 0.4.0+sdk-1.4.341.0 | Apache-2.0 | — |
| `stable_deref_trait` | 1.2.1 | MIT OR Apache-2.0 | [A0180](#notice-a0180) |
| `static_assertions` | 1.1.0 | MIT OR Apache-2.0 | [A0181](#notice-a0181) |
| `strength_reduce` | 0.2.4 | MIT OR Apache-2.0 | [A0174](#notice-a0174) |
| `strict-num` | 0.1.1 | MIT | [A0044](#notice-a0044) |
| `strsim` | 0.11.1 | MIT | [A0045](#notice-a0045) |
| `syn` | 2.0.119 | MIT OR Apache-2.0 | — |
| `syn` | 3.0.10 | MIT OR Apache-2.0 | — |
| `synstructure` | 0.14.0 | MIT | [A0046](#notice-a0046) |
| `sys-locale` | 0.3.2 | MIT OR Apache-2.0 | [A0182](#notice-a0182) |
| `tap` | 1.0.1 | MIT | [A0229](#notice-a0229) |
| `tempfile` | 3.27.0 | MIT OR Apache-2.0 | [A0183](#notice-a0183) |
| `termcolor` | 1.4.1 | Unlicense OR MIT | [A0096](#notice-a0096) |
| `thiserror` | 1.0.69 | MIT OR Apache-2.0 | — |
| `thiserror` | 2.0.21 | MIT OR Apache-2.0 | — |
| `thiserror-impl` | 1.0.69 | MIT OR Apache-2.0 | — |
| `thiserror-impl` | 2.0.21 | MIT OR Apache-2.0 | — |
| `thread_local` | 1.1.10 | MIT OR Apache-2.0 | [A0153](#notice-a0153) |
| `tiff` | 0.11.3 | MIT | [A0047](#notice-a0047), [A0264](#notice-a0264) |
| `time` | 0.3.55 | MIT OR Apache-2.0 | [A0184](#notice-a0184) |
| `time-core` | 0.1.9 | MIT OR Apache-2.0 | [A0184](#notice-a0184) |
| `tiny-skia` | 0.11.4 | BSD-3-Clause | [A0048](#notice-a0048) |
| `tiny-skia-path` | 0.11.4 | BSD-3-Clause | [A0048](#notice-a0048) |
| `tinystr` | 0.8.5 | Unicode-3.0 | [A0021](#notice-a0021) |
| `tinyvec` | 1.13.3 | Zlib OR Apache-2.0 OR MIT | [A0210](#notice-a0210) |
| `tokio` | 1.54.2 | MIT | [A0049](#notice-a0049) |
| `toml_datetime` | 1.1.3+spec-1.1.0 | MIT OR Apache-2.0 | [A0063](#notice-a0063), [A0098](#notice-a0098) |
| `toml_edit` | 0.25.22+spec-1.1.0 | MIT OR Apache-2.0 | [A0063](#notice-a0063), [A0098](#notice-a0098) |
| `toml_parser` | 1.1.7+spec-1.1.0 | MIT OR Apache-2.0 | [A0063](#notice-a0063), [A0098](#notice-a0098) |
| `tracing` | 0.1.45 | MIT | [A0050](#notice-a0050) |
| `tracing-attributes` | 0.1.32 | MIT | [A0050](#notice-a0050) |
| `tracing-core` | 0.1.37 | MIT | [A0050](#notice-a0050), [A0262](#notice-a0262) |
| `tracing-log` | 0.2.0 | MIT | [A0050](#notice-a0050) |
| `tracing-subscriber` | 0.3.24 | MIT | [A0050](#notice-a0050) |
| `transpose` | 0.2.3 | MIT OR Apache-2.0 | [A0079](#notice-a0079), [A0185](#notice-a0185) |
| `tree_magic_mini` | 3.2.2 | MIT | [A0051](#notice-a0051) |
| `ttf-parser` | 0.25.1 | MIT OR Apache-2.0 | [A0173](#notice-a0173) |
| `twox-hash` | 2.1.5 | MIT | [A0230](#notice-a0230) |
| `type-map` | 0.5.1 | MIT/Apache-2.0 | [A0080](#notice-a0080), [A0186](#notice-a0186) |
| `typeid` | 1.0.3 | MIT OR Apache-2.0 | — |
| `uds_windows` | 1.2.1 | MIT | [A0052](#notice-a0052) |
| `uf2-decode` | 0.2.0 | MIT | [A0053](#notice-a0053), [A0260](#notice-a0260) |
| `unescaper` | 0.1.10 | MIT OR GPL-3.0-only | [A0187](#notice-a0187) |
| `unicode-general-category` | 1.1.0 | Apache-2.0 | — |
| `unicode-ident` | 1.0.27 | (MIT OR Apache-2.0) AND Unicode-3.0 | — |
| `unicode-properties` | 0.1.5 | (MIT OR Apache-2.0) AND Unicode-3.0 | [A0001](#notice-a0001), [A0137](#notice-a0137), [A0209](#notice-a0209) |
| `unicode-script` | 0.5.9 | MIT OR Apache-2.0 | [A0081](#notice-a0081), [A0188](#notice-a0188) |
| `unicode-segmentation` | 1.14.0 | MIT OR Apache-2.0 | [A0001](#notice-a0001), [A0137](#notice-a0137) |
| `unicode-width` | 0.2.3 | MIT OR Apache-2.0 | [A0001](#notice-a0001), [A0137](#notice-a0137) |
| `unty` | 0.0.4 | MIT OR Apache-2.0 | [A0082](#notice-a0082), [A0189](#notice-a0189) |
| `url` | 2.5.9 | MIT OR Apache-2.0 | [A0145](#notice-a0145) |
| `urlencoding` | 2.1.3 | MIT | [A0054](#notice-a0054) |
| `utf8_iter` | 1.1.0 | Apache-2.0 OR MIT | [A0007](#notice-a0007), [A0190](#notice-a0190) |
| `utf8parse` | 0.2.2 | Apache-2.0 OR MIT | [A0191](#notice-a0191) |
| `utf_types` | 1.0.0 | Apache-2.0 OR MIT | [A0008](#notice-a0008), [A0190](#notice-a0190) |
| `uuid` | 1.29.3 | Apache-2.0 OR MIT | [A0192](#notice-a0192) |
| `valuable` | 0.1.1 | MIT | [A0249](#notice-a0249) |
| `vello_common` | 0.4.0 | Apache-2.0 OR MIT | [A0193](#notice-a0193) |
| `vello_cpu` | 0.4.0 | Apache-2.0 OR MIT | [A0193](#notice-a0193) |
| `version_check` | 0.9.5 | MIT/Apache-2.0 | [A0194](#notice-a0194) |
| `virtue` | 0.0.18 | MIT | [A0219](#notice-a0219) |
| `walkdir` | 2.5.1 | Unlicense/MIT | [A0096](#notice-a0096) |
| `wasi` | 0.11.1+wasi-snapshot-preview1 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | [A0090](#notice-a0090) |
| `wasip2` | 1.0.4+wasi-0.2.12 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | [A0090](#notice-a0090) |
| `wasm-bindgen` | 0.2.130 | MIT OR Apache-2.0 | [A0113](#notice-a0113) |
| `wasm-bindgen-futures` | 0.4.80 | MIT OR Apache-2.0 | [A0113](#notice-a0113) |
| `wasm-bindgen-macro` | 0.2.130 | MIT OR Apache-2.0 | [A0113](#notice-a0113) |
| `wasm-bindgen-macro-support` | 0.2.130 | MIT OR Apache-2.0 | [A0113](#notice-a0113) |
| `wasm-bindgen-shared` | 0.2.130 | MIT OR Apache-2.0 | [A0113](#notice-a0113) |
| `wayland-backend` | 0.3.17 | MIT | [A0231](#notice-a0231) |
| `wayland-client` | 0.31.15 | MIT | [A0231](#notice-a0231) |
| `wayland-csd-frame` | 0.3.0 | MIT | [A0056](#notice-a0056) |
| `wayland-cursor` | 0.31.14 | MIT | [A0231](#notice-a0231) |
| `wayland-protocols` | 0.32.13 | MIT | [A0231](#notice-a0231), [A0261](#notice-a0261) |
| `wayland-protocols-experimental` | 20250721.0.1 | MIT | [A0231](#notice-a0231) |
| `wayland-protocols-misc` | 0.3.12 | MIT | [A0231](#notice-a0231) |
| `wayland-protocols-plasma` | 0.3.12 | MIT | [A0231](#notice-a0231) |
| `wayland-protocols-wlr` | 0.3.12 | MIT | [A0231](#notice-a0231) |
| `wayland-scanner` | 0.31.11 | MIT | [A0231](#notice-a0231) |
| `wayland-sys` | 0.31.11 | MIT | [A0231](#notice-a0231) |
| `web-sys` | 0.3.107 | MIT OR Apache-2.0 | [A0113](#notice-a0113) |
| `web-time` | 1.1.0 | MIT OR Apache-2.0 | [A0083](#notice-a0083), [A0195](#notice-a0195) |
| `webbrowser` | 1.2.8 | MIT OR Apache-2.0 | [A0084](#notice-a0084), [A0196](#notice-a0196) |
| `weezl` | 0.1.12 | MIT OR Apache-2.0 | [A0197](#notice-a0197) |
| `wgpu` | 30.0.2 | MIT OR Apache-2.0 | [A0214](#notice-a0214) |
| `wgpu-core` | 30.0.2 | MIT OR Apache-2.0 | [A0214](#notice-a0214) |
| `wgpu-core-deps-apple` | 30.0.2 | MIT OR Apache-2.0 | [A0214](#notice-a0214) |
| `wgpu-core-deps-emscripten` | 30.0.2 | MIT OR Apache-2.0 | [A0214](#notice-a0214) |
| `wgpu-core-deps-wasm` | 30.0.2 | MIT OR Apache-2.0 | [A0214](#notice-a0214) |
| `wgpu-core-deps-windows-linux-android` | 30.0.2 | MIT OR Apache-2.0 | [A0214](#notice-a0214) |
| `wgpu-hal` | 30.0.2 | MIT OR Apache-2.0 | [A0214](#notice-a0214) |
| `wgpu-naga-bridge` | 30.0.2 | MIT OR Apache-2.0 | [A0214](#notice-a0214) |
| `wgpu-types` | 30.0.2 | MIT OR Apache-2.0 | [A0214](#notice-a0214) |
| `winapi-util` | 0.1.11 | Unlicense OR MIT | [A0175](#notice-a0175) |
| `windows` | 0.62.2 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows-collections` | 0.3.2 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows-core` | 0.62.2 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows-future` | 0.3.2 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows-implement` | 0.60.2 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows-interface` | 0.59.3 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows-link` | 0.100.0 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows-link` | 0.101.0 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows-link` | 0.2.1 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows-numerics` | 0.3.1 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows-result` | 0.4.1 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows-strings` | 0.5.1 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows-sys` | 0.101.0 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows-sys` | 0.52.0 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows-sys` | 0.59.0 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows-sys` | 0.61.2 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows-targets` | 0.52.6 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows-threading` | 0.2.1 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows_aarch64_gnullvm` | 0.52.6 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows_aarch64_msvc` | 0.52.6 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows_i686_gnu` | 0.52.6 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows_i686_gnullvm` | 0.52.6 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows_i686_msvc` | 0.52.6 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows_x86_64_gnu` | 0.52.6 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows_x86_64_gnullvm` | 0.52.6 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `windows_x86_64_msvc` | 0.52.6 | MIT OR Apache-2.0 | [A0258](#notice-a0258), [A0259](#notice-a0259) |
| `winit` | 0.30.13 | Apache-2.0 | — |
| `winnow` | 1.0.5 | MIT | — |
| `wit-bindgen` | 0.57.1 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | [A0090](#notice-a0090) |
| `wl-clipboard-rs` | 0.9.5 | MIT OR Apache-2.0 | [A0198](#notice-a0198) |
| `writeable` | 0.6.4 | Unicode-3.0 | [A0021](#notice-a0021) |
| `wyz` | 0.5.1 | MIT | [A0220](#notice-a0220) |
| `x11-dl` | 2.21.0 | MIT | — |
| `x11rb` | 0.13.2 | MIT OR Apache-2.0 | [A0199](#notice-a0199) |
| `x11rb-protocol` | 0.13.2 | MIT OR Apache-2.0 | [A0199](#notice-a0199) |
| `xcursor` | 0.3.12 | MIT | [A0055](#notice-a0055) |
| `xkbcommon-dl` | 0.4.2 | MIT | [A0056](#notice-a0056) |
| `xkeysym` | 0.2.1 | MIT OR Apache-2.0 OR Zlib | [A0085](#notice-a0085), [A0200](#notice-a0200) |
| `xml-rs` | 0.8.29 | MIT | [A0057](#notice-a0057) |
| `yaml_serde` | 0.10.7 | MIT OR Apache-2.0 | — |
| `yeslogic-fontconfig-sys` | 6.0.2 | MIT | [A0058](#notice-a0058) |
| `yoke` | 0.8.4 | Unicode-3.0 | [A0021](#notice-a0021) |
| `yoke-derive` | 0.8.4 | Unicode-3.0 | [A0021](#notice-a0021) |
| `zbus` | 5.19.0 | MIT | [A0059](#notice-a0059) |
| `zbus-lockstep` | 0.5.2 | MIT | — |
| `zbus-lockstep-macros` | 0.5.2 | MIT | — |
| `zbus_macros` | 5.19.0 | MIT | [A0059](#notice-a0059) |
| `zbus_names` | 4.3.5 | MIT | [A0059](#notice-a0059) |
| `zbus_xml` | 5.2.1 | MIT | [A0059](#notice-a0059) |
| `zcheapstr` | 1.4.0 | MIT | [A0060](#notice-a0060) |
| `zerocopy` | 0.8.66 | BSD-2-Clause OR Apache-2.0 OR MIT | [A0086](#notice-a0086), [A0093](#notice-a0093) |
| `zerocopy-derive` | 0.8.66 | BSD-2-Clause OR Apache-2.0 OR MIT | [A0086](#notice-a0086), [A0093](#notice-a0093) |
| `zerofrom` | 0.1.8 | Unicode-3.0 | [A0021](#notice-a0021) |
| `zerofrom-derive` | 0.1.8 | Unicode-3.0 | [A0021](#notice-a0021) |
| `zerotrie` | 0.2.5 | Unicode-3.0 | [A0021](#notice-a0021) |
| `zerovec` | 0.11.9 | Unicode-3.0 | [A0021](#notice-a0021) |
| `zerovec-derive` | 0.11.7 | Unicode-3.0 | [A0021](#notice-a0021) |
| `zlib-rs` | 0.6.10 | Zlib | [A0061](#notice-a0061) |
| `zmij` | 1.0.23 | MIT | — |
| `zune-core` | 0.5.5 | MIT OR Apache-2.0 OR Zlib | [A0201](#notice-a0201), [A0211](#notice-a0211) |
| `zune-jpeg` | 0.5.17 | MIT OR Apache-2.0 OR Zlib | [A0201](#notice-a0201), [A0211](#notice-a0211) |
| `zvariant` | 5.15.1 | MIT | [A0059](#notice-a0059) |
| `zvariant_derive` | 5.15.1 | MIT | [A0059](#notice-a0059) |
| `zvariant_utils` | 4.2.0 | MIT | — |

## License texts

### MIT

Third-party MIT packages use the MIT terms in
[LICENSE-MIT](LICENSE-MIT); their copyright notices are in
[Attribution notices](#attribution-notices).

### Apache-2.0

Third-party Apache-2.0 packages use the terms in
[LICENSE-APACHE](LICENSE-APACHE).

### BSD-2-Clause

```text
Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are
met:

1. Redistributions of source code must retain the above copyright
   notice, this list of conditions and the following disclaimer.

2. Redistributions in binary form must reproduce the above copyright
   notice, this list of conditions and the following disclaimer in the
   documentation and/or other materials provided with the
   distribution.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

### BSD-3-Clause

```text
Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are
met:

  * Redistributions of source code must retain the above copyright
    notice, this list of conditions and the following disclaimer.

  * Redistributions in binary form must reproduce the above copyright
    notice, this list of conditions and the following disclaimer in
    the documentation and/or other materials provided with the
    distribution.

  * Neither the name of the copyright holder nor the names of its
    contributors may be used to endorse or promote products derived
    from this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
OWNER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

### BSL-1.0

```text
Boost Software License - Version 1.0 - August 17th, 2003

Permission is hereby granted, free of charge, to any person or organization
obtaining a copy of the software and accompanying documentation covered by
this license (the "Software") to use, reproduce, display, distribute,
execute, and transmit the Software, and to prepare derivative works of the
Software, and to permit third-parties to whom the Software is furnished to
do so, all subject to the following:

The copyright notices in the Software and this entire statement, including
the above license grant, this restriction and the following disclaimer,
must be included in all copies of the Software, in whole or in part, and
all derivative works of the Software, unless such copies or derivative
works are solely in the form of machine-executable object code generated by
a source language processor.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE, TITLE AND NON-INFRINGEMENT. IN NO EVENT
SHALL THE COPYRIGHT HOLDERS OR ANYONE DISTRIBUTING THE SOFTWARE BE LIABLE
FOR ANY DAMAGES OR OTHER LIABILITY, WHETHER IN CONTRACT, TORT OR OTHERWISE,
ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
DEALINGS IN THE SOFTWARE.
```

### CC0-1.0

```text
Creative Commons Legal Code

CC0 1.0 Universal

    CREATIVE COMMONS CORPORATION IS NOT A LAW FIRM AND DOES NOT PROVIDE
    LEGAL SERVICES. DISTRIBUTION OF THIS DOCUMENT DOES NOT CREATE AN
    ATTORNEY-CLIENT RELATIONSHIP. CREATIVE COMMONS PROVIDES THIS
    INFORMATION ON AN "AS-IS" BASIS. CREATIVE COMMONS MAKES NO WARRANTIES
    REGARDING THE USE OF THIS DOCUMENT OR THE INFORMATION OR WORKS
    PROVIDED HEREUNDER, AND DISCLAIMS LIABILITY FOR DAMAGES RESULTING FROM
    THE USE OF THIS DOCUMENT OR THE INFORMATION OR WORKS PROVIDED
    HEREUNDER.

Statement of Purpose

The laws of most jurisdictions throughout the world automatically confer
exclusive Copyright and Related Rights (defined below) upon the creator
and subsequent owner(s) (each and all, an "owner") of an original work of
authorship and/or a database (each, a "Work").

Certain owners wish to permanently relinquish those rights to a Work for
the purpose of contributing to a commons of creative, cultural and
scientific works ("Commons") that the public can reliably and without fear
of later claims of infringement build upon, modify, incorporate in other
works, reuse and redistribute as freely as possible in any form whatsoever
and for any purposes, including without limitation commercial purposes.
These owners may contribute to the Commons to promote the ideal of a free
culture and the further production of creative, cultural and scientific
works, or to gain reputation or greater distribution for their Work in
part through the use and efforts of others.

For these and/or other purposes and motivations, and without any
expectation of additional consideration or compensation, the person
associating CC0 with a Work (the "Affirmer"), to the extent that he or she
is an owner of Copyright and Related Rights in the Work, voluntarily
elects to apply CC0 to the Work and publicly distribute the Work under its
terms, with knowledge of his or her Copyright and Related Rights in the
Work and the meaning and intended legal effect of CC0 on those rights.

1. Copyright and Related Rights. A Work made available under CC0 may be
protected by copyright and related or neighboring rights ("Copyright and
Related Rights"). Copyright and Related Rights include, but are not
limited to, the following:

  i. the right to reproduce, adapt, distribute, perform, display,
     communicate, and translate a Work;
 ii. moral rights retained by the original author(s) and/or performer(s);
iii. publicity and privacy rights pertaining to a person's image or
     likeness depicted in a Work;
 iv. rights protecting against unfair competition in regards to a Work,
     subject to the limitations in paragraph 4(a), below;
  v. rights protecting the extraction, dissemination, use and reuse of data
     in a Work;
 vi. database rights (such as those arising under Directive 96/9/EC of the
     European Parliament and of the Council of 11 March 1996 on the legal
     protection of databases, and under any national implementation
     thereof, including any amended or successor version of such
     directive); and
vii. other similar, equivalent or corresponding rights throughout the
     world based on applicable law or treaty, and any national
     implementations thereof.

2. Waiver. To the greatest extent permitted by, but not in contravention
of, applicable law, Affirmer hereby overtly, fully, permanently,
irrevocably and unconditionally waives, abandons, and surrenders all of
Affirmer's Copyright and Related Rights and associated claims and causes
of action, whether now known or unknown (including existing as well as
future claims and causes of action), in the Work (i) in all territories
worldwide, (ii) for the maximum duration provided by applicable law or
treaty (including future time extensions), (iii) in any current or future
medium and for any number of copies, and (iv) for any purpose whatsoever,
including without limitation commercial, advertising or promotional
purposes (the "Waiver"). Affirmer makes the Waiver for the benefit of each
member of the public at large and to the detriment of Affirmer's heirs and
successors, fully intending that such Waiver shall not be subject to
revocation, rescission, cancellation, termination, or any other legal or
equitable action to disrupt the quiet enjoyment of the Work by the public
as contemplated by Affirmer's express Statement of Purpose.

3. Public License Fallback. Should any part of the Waiver for any reason
be judged legally invalid or ineffective under applicable law, then the
Waiver shall be preserved to the maximum extent permitted taking into
account Affirmer's express Statement of Purpose. In addition, to the
extent the Waiver is so judged Affirmer hereby grants to each affected
person a royalty-free, non transferable, non sublicensable, non exclusive,
irrevocable and unconditional license to exercise Affirmer's Copyright and
Related Rights in the Work (i) in all territories worldwide, (ii) for the
maximum duration provided by applicable law or treaty (including future
time extensions), (iii) in any current or future medium and for any number
of copies, and (iv) for any purpose whatsoever, including without
limitation commercial, advertising or promotional purposes (the
"License"). The License shall be deemed effective as of the date CC0 was
applied by Affirmer to the Work. Should any part of the License for any
reason be judged legally invalid or ineffective under applicable law, such
partial invalidity or ineffectiveness shall not invalidate the remainder
of the License, and in such case Affirmer hereby affirms that he or she
will not (i) exercise any of his or her remaining Copyright and Related
Rights in the Work or (ii) assert any associated claims and causes of
action with respect to the Work, in either case contrary to Affirmer's
express Statement of Purpose.

4. Limitations and Disclaimers.

 a. No trademark or patent rights held by Affirmer are waived, abandoned,
    surrendered, licensed or otherwise affected by this document.
 b. Affirmer offers the Work as-is and makes no representations or
    warranties of any kind concerning the Work, express, implied,
    statutory or otherwise, including without limitation warranties of
    title, merchantability, fitness for a particular purpose, non
    infringement, or the absence of latent or other defects, accuracy, or
    the present or absence of errors, whether or not discoverable, all to
    the greatest extent permissible under applicable law.
 c. Affirmer disclaims responsibility for clearing rights of other persons
    that may apply to the Work or any use thereof, including without
    limitation any person's Copyright and Related Rights in the Work.
    Further, Affirmer disclaims responsibility for obtaining any necessary
    consents, permissions or other rights required for any use of the
    Work.
 d. Affirmer understands and acknowledges that Creative Commons is not a
    party to this document and has no duty or obligation with respect to
    this CC0 or use of the Work.
```

### ISC

```text
Permission to use, copy, modify, and/or distribute this software for any purpose
with or without fee is hereby granted, provided that the above copyright notice
and this permission notice appear in all copies.

THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES WITH
REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF MERCHANTABILITY AND
FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR ANY SPECIAL, DIRECT,
INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES WHATSOEVER RESULTING FROM LOSS
OF USE, DATA OR PROFITS, WHETHER IN AN ACTION OF CONTRACT, NEGLIGENCE OR OTHER
TORTIOUS ACTION, ARISING OUT OF OR IN CONNECTION WITH THE USE OR PERFORMANCE OF
THIS SOFTWARE.
```

### OFL-1.1

```text
This Font Software is licensed under the SIL Open Font License,
Version 1.1.

This license is copied below, and is also available with a FAQ at:
http://scripts.sil.org/OFL

-----------------------------------------------------------
SIL OPEN FONT LICENSE Version 1.1 - 26 February 2007
-----------------------------------------------------------

PREAMBLE
The goals of the Open Font License (OFL) are to stimulate worldwide
development of collaborative font projects, to support the font
creation efforts of academic and linguistic communities, and to
provide a free and open framework in which fonts may be shared and
improved in partnership with others.

The OFL allows the licensed fonts to be used, studied, modified and
redistributed freely as long as they are not sold by themselves. The
fonts, including any derivative works, can be bundled, embedded,
redistributed and/or sold with any software provided that any reserved
names are not used by derivative works. The fonts and derivatives,
however, cannot be released under any other type of license. The
requirement for fonts to remain under this license does not apply to
any document created using the fonts or their derivatives.

DEFINITIONS
"Font Software" refers to the set of files released by the Copyright
Holder(s) under this license and clearly marked as such. This may
include source files, build scripts and documentation.

"Reserved Font Name" refers to any names specified as such after the
copyright statement(s).

"Original Version" refers to the collection of Font Software
components as distributed by the Copyright Holder(s).

"Modified Version" refers to any derivative made by adding to,
deleting, or substituting -- in part or in whole -- any of the
components of the Original Version, by changing formats or by porting
the Font Software to a new environment.

"Author" refers to any designer, engineer, programmer, technical
writer or other person who contributed to the Font Software.

PERMISSION & CONDITIONS
Permission is hereby granted, free of charge, to any person obtaining
a copy of the Font Software, to use, study, copy, merge, embed,
modify, redistribute, and sell modified and unmodified copies of the
Font Software, subject to the following conditions:

1) Neither the Font Software nor any of its individual components, in
Original or Modified Versions, may be sold by itself.

2) Original or Modified Versions of the Font Software may be bundled,
redistributed and/or sold with any software, provided that each copy
contains the above copyright notice and this license. These can be
included either as stand-alone text files, human-readable headers or
in the appropriate machine-readable metadata fields within text or
binary files as long as those fields can be easily viewed by the user.

3) No Modified Version of the Font Software may use the Reserved Font
Name(s) unless explicit written permission is granted by the
corresponding Copyright Holder. This restriction only applies to the
primary font name as presented to the users.

4) The name(s) of the Copyright Holder(s) or the Author(s) of the Font
Software shall not be used to promote, endorse or advertise any
Modified Version, except to acknowledge the contribution(s) of the
Copyright Holder(s) and the Author(s) or with their explicit written
permission.

5) The Font Software, modified or unmodified, in part or in whole,
must be distributed entirely under this license, and must not be
distributed under any other license. The requirement for fonts to
remain under this license does not apply to any document created using
the Font Software.

TERMINATION
This license becomes null and void if any of the above conditions are
not met.

DISCLAIMER
THE FONT SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO ANY WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT
OF COPYRIGHT, PATENT, TRADEMARK, OR OTHER RIGHT. IN NO EVENT SHALL THE
COPYRIGHT HOLDER BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
INCLUDING ANY GENERAL, SPECIAL, INDIRECT, INCIDENTAL, OR CONSEQUENTIAL
DAMAGES, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
FROM, OUT OF THE USE OR INABILITY TO USE THE FONT SOFTWARE OR FROM
OTHER DEALINGS IN THE FONT SOFTWARE.
```

### Ubuntu-font-1.0

```text
-------------------------------
UBUNTU FONT LICENCE Version 1.0
-------------------------------

PREAMBLE
This licence allows the licensed fonts to be used, studied, modified and
redistributed freely. The fonts, including any derivative works, can be
bundled, embedded, and redistributed provided the terms of this licence
are met. The fonts and derivatives, however, cannot be released under
any other licence. The requirement for fonts to remain under this
licence does not require any document created using the fonts or their
derivatives to be published under this licence, as long as the primary
purpose of the document is not to be a vehicle for the distribution of
the fonts.

DEFINITIONS
"Font Software" refers to the set of files released by the Copyright
Holder(s) under this licence and clearly marked as such. This may
include source files, build scripts and documentation.

"Original Version" refers to the collection of Font Software components
as received under this licence.

"Modified Version" refers to any derivative made by adding to, deleting,
or substituting -- in part or in whole -- any of the components of the
Original Version, by changing formats or by porting the Font Software to
a new environment.

"Copyright Holder(s)" refers to all individuals and companies who have a
copyright ownership of the Font Software.

"Substantially Changed" refers to Modified Versions which can be easily
identified as dissimilar to the Font Software by users of the Font
Software comparing the Original Version with the Modified Version.

To "Propagate" a work means to do anything with it that, without
permission, would make you directly or secondarily liable for
infringement under applicable copyright law, except executing it on a
computer or modifying a private copy. Propagation includes copying,
distribution (with or without modification and with or without charging
a redistribution fee), making available to the public, and in some
countries other activities as well.

PERMISSION & CONDITIONS
This licence does not grant any rights under trademark law and all such
rights are reserved.

Permission is hereby granted, free of charge, to any person obtaining a
copy of the Font Software, to propagate the Font Software, subject to
the below conditions:

1) Each copy of the Font Software must contain the above copyright
notice and this licence. These can be included either as stand-alone
text files, human-readable headers or in the appropriate machine-
readable metadata fields within text or binary files as long as those
fields can be easily viewed by the user.

2) The font name complies with the following:
(a) The Original Version must retain its name, unmodified.
(b) Modified Versions which are Substantially Changed must be renamed to
avoid use of the name of the Original Version or similar names entirely.
(c) Modified Versions which are not Substantially Changed must be
renamed to both (i) retain the name of the Original Version and (ii) add
additional naming elements to distinguish the Modified Version from the
Original Version. The name of such Modified Versions must be the name of
the Original Version, with "derivative X" where X represents the name of
the new work, appended to that name.

3) The name(s) of the Copyright Holder(s) and any contributor to the
Font Software shall not be used to promote, endorse or advertise any
Modified Version, except (i) as required by this licence, (ii) to
acknowledge the contribution(s) of the Copyright Holder(s) or (iii) with
their explicit written permission.

4) The Font Software, modified or unmodified, in part or in whole, must
be distributed entirely under this licence, and must not be distributed
under any other licence. The requirement for fonts to remain under this
licence does not affect any document created using the Font Software,
except any version of the Font Software extracted from a document
created using the Font Software may only be distributed under this
licence.

TERMINATION
This licence becomes null and void if any of the above conditions are
not met.

DISCLAIMER
THE FONT SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO ANY WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT OF
COPYRIGHT, PATENT, TRADEMARK, OR OTHER RIGHT. IN NO EVENT SHALL THE
COPYRIGHT HOLDER BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
INCLUDING ANY GENERAL, SPECIAL, INDIRECT, INCIDENTAL, OR CONSEQUENTIAL
DAMAGES, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
FROM, OUT OF THE USE OR INABILITY TO USE THE FONT SOFTWARE OR FROM OTHER
DEALINGS IN THE FONT SOFTWARE.
```

### Unicode-3.0

```text
UNICODE LICENSE V3

COPYRIGHT AND PERMISSION NOTICE

Copyright © 1991-2023 Unicode, Inc.

NOTICE TO USER: Carefully read the following legal agreement. BY
DOWNLOADING, INSTALLING, COPYING OR OTHERWISE USING DATA FILES, AND/OR
SOFTWARE, YOU UNEQUIVOCALLY ACCEPT, AND AGREE TO BE BOUND BY, ALL OF THE
TERMS AND CONDITIONS OF THIS AGREEMENT. IF YOU DO NOT AGREE, DO NOT
DOWNLOAD, INSTALL, COPY, DISTRIBUTE OR USE THE DATA FILES OR SOFTWARE.

Permission is hereby granted, free of charge, to any person obtaining a
copy of data files and any associated documentation (the "Data Files") or
software and any associated documentation (the "Software") to deal in the
Data Files or Software without restriction, including without limitation
the rights to use, copy, modify, merge, publish, distribute, and/or sell
copies of the Data Files or Software, and to permit persons to whom the
Data Files or Software are furnished to do so, provided that either (a)
this copyright and permission notice appear with all copies of the Data
Files or Software, or (b) this copyright and permission notice appear in
associated Documentation.

THE DATA FILES AND SOFTWARE ARE PROVIDED "AS IS", WITHOUT WARRANTY OF ANY
KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT OF
THIRD PARTY RIGHTS.

IN NO EVENT SHALL THE COPYRIGHT HOLDER OR HOLDERS INCLUDED IN THIS NOTICE
BE LIABLE FOR ANY CLAIM, OR ANY SPECIAL INDIRECT OR CONSEQUENTIAL DAMAGES,
OR ANY DAMAGES WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS,
WHETHER IN AN ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION,
ARISING OUT OF OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THE DATA
FILES OR SOFTWARE.

Except as contained in this notice, the name of a copyright holder shall
not be used in advertising or otherwise to promote the sale, use or other
dealings in these Data Files or Software without prior written
authorization of the copyright holder.
```

### Zlib

```text
This software is provided 'as-is', without any express or implied
warranty.  In no event will the authors be held liable for any damages
arising from the use of this software.

Permission is granted to anyone to use this software for any purpose,
including commercial applications, and to alter it and redistribute it
freely, subject to the following restrictions:

1. The origin of this software must not be misrepresented; you must not
   claim that you wrote the original software. If you use this software
   in a product, an acknowledgment in the product documentation would be
   appreciated but is not required.
2. Altered source versions must be plainly marked as such, and must not be
   misrepresented as being the original software.
3. This notice may not be removed or altered from any source distribution.
```

### MPL-2.0

The complete terms are in
[LICENSES/MPL-2.0.txt](LICENSES/MPL-2.0.txt). The `serialport`
source offer is in [LICENSES/SOURCE-OFFER.md](LICENSES/SOURCE-OFFER.md).

## Attribution notices

The identifiers below are referenced by the package table. Common standard
license bodies already given above are not repeated here.

<a id="notice-a0001"></a>
**A0001**

```text
Licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
<LICENSE-MIT or http://opensource.org/licenses/MIT>, at your
option. All files in the project carrying such notice may not be
copied, modified, or distributed except according to those terms.
```

<a id="notice-a0002"></a>
**A0002**

```text
Copyright 2012-2016 The Rust Project Developers.
Copyright 2016-2026 Frank Denis.

Licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
<LICENSE-MIT or http://opensource.org/licenses/MIT>, at your
option.
```

<a id="notice-a0003"></a>
**A0003**

```text
Copyright 2016 The IHEX Developers.

Licensed under the MIT license <LICENSE-MIT or http://opensource.org/licenses/MIT>.
All files in the project carrying such notice may not be copied, modified, or
distributed except according to those terms.
```

<a id="notice-a0004"></a>
**A0004**

```text
Short version for non-lawyers:

`linux-raw-sys` is triple-licensed under Apache 2.0 with the LLVM Exception,
Apache 2.0, and MIT terms.

Longer version:

Copyrights in the `linux-raw-sys` project are retained by their contributors.
No copyright assignment is required to contribute to the `linux-raw-sys`
project.

Some files include code derived from Rust's `libstd`; see the comments in
the code for details.

Except as otherwise noted (below and/or in individual files), `linux-raw-sys`
is licensed under:

 - the Apache License, Version 2.0, with the LLVM Exception
   <LICENSE-Apache-2.0_WITH_LLVM-exception> or
   <http://llvm.org/foundation/relicensing/LICENSE.txt>
 - the Apache License, Version 2.0
   <LICENSE-APACHE> or
   <http://www.apache.org/licenses/LICENSE-2.0>,
 - or the MIT license
   <LICENSE-MIT> or
   <http://opensource.org/licenses/MIT>,

at your option.
```

<a id="notice-a0005"></a>
**A0005**

```text
Copyrights in the Rand project are retained by their contributors. No
copyright assignment is required to contribute to the Rand project.

For full authorship information, see the version control history.

Except as otherwise noted (below and/or in individual files), Rand is
licensed under the Apache License, Version 2.0 <LICENSE-APACHE> or
<http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
<LICENSE-MIT> or <http://opensource.org/licenses/MIT>, at your option.

The Rand project includes code from the Rust project
published under these same licenses.
```

<a id="notice-a0006"></a>
**A0006**

```text
Short version for non-lawyers:

`rustix` is triple-licensed under Apache 2.0 with the LLVM Exception,
Apache 2.0, and MIT terms.

Longer version:

Copyrights in the `rustix` project are retained by their contributors.
No copyright assignment is required to contribute to the `rustix`
project.

Some files include code derived from Rust's `libstd`; see the comments in
the code for details.

Except as otherwise noted (below and/or in individual files), `rustix`
is licensed under:

 - the Apache License, Version 2.0, with the LLVM Exception
   <LICENSE-Apache-2.0_WITH_LLVM-exception> or
   <http://llvm.org/foundation/relicensing/LICENSE.txt>
 - the Apache License, Version 2.0
   <LICENSE-APACHE> or
   <http://www.apache.org/licenses/LICENSE-2.0>,
 - or the MIT license
   <LICENSE-MIT> or
   <http://opensource.org/licenses/MIT>,

at your option.
```

<a id="notice-a0007"></a>
**A0007**

```text
Copyright Mozilla Foundation

Licensed under the Apache License (Version 2.0), or the MIT license,
(the "Licenses") at your option. You may not use this file except in
compliance with one of the Licenses. You may obtain copies of the
Licenses at:

   https://www.apache.org/licenses/LICENSE-2.0
   https://opensource.org/licenses/MIT

Unless required by applicable law or agreed to in writing, software
distributed under the Licenses is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the Licenses for the specific language governing permissions and
limitations under the Licenses.

--

Test code is dedicated to the Public Domain when so designated (see
the individual files for PD/CC0-dedicated sections).

--

The implementation for Utf8CharIndices was adapted from the
CharIndices implementation of the Rust standard library at revision
ab32548539ec38a939c1b58599249f3b54130026
(https://github.com/rust-lang/rust/blob/ab32548539ec38a939c1b58599249f3b54130026/library/core/src/str/iter.rs).

Excerpt from https://github.com/rust-lang/rust/blob/ab32548539ec38a939c1b58599249f3b54130026/COPYRIGHT ,
which refers to
https://github.com/rust-lang/rust/blob/ab32548539ec38a939c1b58599249f3b54130026/LICENSE-APACHE
and
https://github.com/rust-lang/rust/blob/ab32548539ec38a939c1b58599249f3b54130026/LICENSE-MIT
:

For full authorship information, see the version control history or
https://thanks.rust-lang.org

Except as otherwise noted (below and/or in individual files), Rust is
licensed under the Apache License, Version 2.0 <LICENSE-APACHE> or
<http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
<LICENSE-MIT> or <http://opensource.org/licenses/MIT>, at your option.
```

<a id="notice-a0008"></a>
**A0008**

```text
Copyright Mozilla Foundation

Licensed under the Apache License (Version 2.0), or the MIT license,
(the "Licenses") at your option. You may not use this file except in
compliance with one of the Licenses. You may obtain copies of the
Licenses at:

   https://www.apache.org/licenses/LICENSE-2.0
   https://opensource.org/licenses/MIT

Unless required by applicable law or agreed to in writing, software
distributed under the Licenses is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the Licenses for the specific language governing permissions and
limitations under the Licenses.

--

Test code is dedicated to the Public Domain when so designated (see
the individual files for PD/CC0-dedicated sections).
```

<a id="notice-a0009"></a>
**A0009**

```text
# License

## GameActivity

The third-party glue code, under the game-activity-csrc/ directory is covered by
the Apache 2.0 license only:

Apache License, Version 2.0 (LICENSE-APACHE or <http://www.apache.org/licenses/LICENSE-2.0>)

## SDK Documentation

Documentation for APIs that are direct bindings of Android platform APIs are covered
by the Apache 2.0 license only:

Apache License, Version 2.0 (LICENSE-APACHE or <http://www.apache.org/licenses/LICENSE-2.0>)

## android-activity

All other code is dual-licensed under either

- MIT License (LICENSE-MIT or <http://opensource.org/licenses/MIT>)
- Apache License, Version 2.0 (LICENSE-APACHE or <http://www.apache.org/licenses/LICENSE-2.0>)

at your option.
```

<a id="notice-a0010"></a>
**A0010**

Copyright (c) 2020 Mikhail Lappo

<a id="notice-a0011"></a>
**A0011**

```text
Copyright (c) 2015 David Roundy <roundyd@physics.oregonstate.edu>
All rights reserved.
```

<a id="notice-a0012"></a>
**A0012**

Copyright (c) 2020 Bilal Elmoussaoui

<a id="notice-a0013"></a>
**A0013**

Copyright (c) 2018 Carl Lerche

<a id="notice-a0014"></a>
**A0014**

Copyright (c) 2020 Katharos Technology

<a id="notice-a0015"></a>
**A0015**

Copyright 2017-2023 Eira Fransham.

<a id="notice-a0016"></a>
**A0016**

```text
Copyright © 2021 The pdf-rs contributers.

Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the “Software”), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED “AS IS”, WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
```

<a id="notice-a0017"></a>
**A0017**

Copyright (c) 2024 Orson Peters

<a id="notice-a0018"></a>
**A0018**

Copyright 2022 Kirill Chibisov

<a id="notice-a0019"></a>
**A0019**

```text
Copyright © 2022 Kirill Chibisov

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the “Software”), to deal
in the Software without restriction, including without limitation the rights to
use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies
of the Software, and to permit persons to whom the Software is furnished to do
so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED “AS IS”, WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL
THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

<a id="notice-a0020"></a>
**A0020**

```text
Copyright (c) HarfBuzz developers
Copyright (c) 2020 Yevhenii Reizner
```

<a id="notice-a0021"></a>
**A0021**

```text
Copyright © 2020-2024 Unicode, Inc.

Portions of ICU4X may have been adapted from ICU4C and/or ICU4J.
ICU 1.8.1 to ICU 57.1 © 1995-2016 International Business Machines Corporation and others.
```

<a id="notice-a0022"></a>
**A0022**

Copyright (c) Hanno Braun and contributors

<a id="notice-a0023"></a>
**A0023**

Copyright (c) 2016 William Orr <will@worrbase.com>

<a id="notice-a0024"></a>
**A0024**

Copyright © 2015, Simonas Kazlauskas

<a id="notice-a0025"></a>
**A0025**

Copyright (c) 2023 4lDO2

<a id="notice-a0026"></a>
**A0026**

Copyright (c) 2015 David Cuddeback

<a id="notice-a0027"></a>
**A0027**

Copyright (c) 2019 Eliza Weisman

<a id="notice-a0028"></a>
**A0028**

Copyright (c) 2017 Gilad Naaman

<a id="notice-a0029"></a>
**A0029**

```text
Copyright 2013-2014 RAD Game Tools and Valve Software
Copyright 2010-2014 Rich Geldreich and Tenacious Software LLC
Copyright (c) 2017 Frommi
Copyright (c) 2017-2024 oyvindln
```

<a id="notice-a0030"></a>
**A0030**

Copyright (c) 2014 Carl Lerche and other MIO contributors

<a id="notice-a0031"></a>
**A0031**

Copyright (c) 2015 Carl Lerche + nix-rust Authors

<a id="notice-a0032"></a>
**A0032**

Copyright (c) 2014-2019 Geoffroy Couprie

<a id="notice-a0033"></a>
**A0033**

```text
Copyright (c) 2014 Benjamin Sago
Copyright (c) 2021-2022 The Nushell Project Developers
```

<a id="notice-a0034"></a>
**A0034**

Copyright (c) 2015-2019 Jeremy Soller

<a id="notice-a0035"></a>
**A0035**

Copyright (c) 2014-2022 Steven Fackler, Yuki Okushi

<a id="notice-a0036"></a>
**A0036**

```text
Copyright (c) 2017 Redox OS Developers

MIT License
```

<a id="notice-a0037"></a>
**A0037**

Copyright (c) 2022 Bartłomiej Maryńczak

<a id="notice-a0038"></a>
**A0038**

Copyright (c) 2017 Evgeny Safronov

<a id="notice-a0039"></a>
**A0039**

Copyright (c) 2019 Moritz Borcherding

<a id="notice-a0040"></a>
**A0040**

Copyright (c) m4b 2016

<a id="notice-a0041"></a>
**A0041**

Copyright (c) 2019 Carl Lerche

<a id="notice-a0042"></a>
**A0042**

Copyright (c) 2021 Orson Peters <orsonpeters@gmail.com>

<a id="notice-a0043"></a>
**A0043**

Copyright (c) 2018 Lucas Timmins & Victor Berger

<a id="notice-a0044"></a>
**A0044**

Copyright (c) 2022 Yevhenii Reizner

<a id="notice-a0045"></a>
**A0045**

```text
Copyright (c) 2015 Danny Guo
Copyright (c) 2016 Titus Wormer <tituswormer@gmail.com>
Copyright (c) 2018 Akash Kurdekar
```

<a id="notice-a0046"></a>
**A0046**

Copyright 2016 Nika Layzell

<a id="notice-a0047"></a>
**A0047**

Copyright (c) 2018 PistonDevelopers

<a id="notice-a0048"></a>
**A0048**

```text
Copyright (c) 2011 Google Inc. All rights reserved.
Copyright (c) 2020 Yevhenii Reizner All rights reserved.
```

<a id="notice-a0049"></a>
**A0049**

Copyright (c) Tokio Contributors

<a id="notice-a0050"></a>
**A0050**

Copyright (c) 2019 Tokio Contributors

<a id="notice-a0051"></a>
**A0051**

Copyright (c) 2017 Aaron Hancock

<a id="notice-a0052"></a>
**A0052**

```text
MIT License

    Copyright (c) Microsoft Corporation. All rights reserved.

    Permission is hereby granted, free of charge, to any person obtaining a copy
    of this software and associated documentation files (the "Software"), to deal
    in the Software without restriction, including without limitation the rights
    to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
    copies of the Software, and to permit persons to whom the Software is
    furnished to do so, subject to the following conditions:

    The above copyright notice and this permission notice shall be included in all
    copies or substantial portions of the Software.

    THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
    IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
    FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
    AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
    LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
    OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
    SOFTWARE
```

<a id="notice-a0053"></a>
**A0053**

Copyright (c) 2023 Tommy G

<a id="notice-a0054"></a>
**A0054**

```text
© 2016 Bertram Truong
© 2021 Kornel Lesiński
```

<a id="notice-a0055"></a>
**A0055**

Copyright (c) 2020 Samuele Esposito

<a id="notice-a0056"></a>
**A0056**

Copyright (c) 2023 Kirill Chibisov

<a id="notice-a0057"></a>
**A0057**

Copyright (c) 2014 Vladimir Matveev

<a id="notice-a0058"></a>
**A0058**

```text
Copyright 2019 YesLogic Pty. Ltd.
Copyright 2016 Manuel Reinhardt
Copyright 2014 Austin Bonander
Copyright 2013 The Servo Project Developers.
```

<a id="notice-a0059"></a>
**A0059**

Copyright (c) 2024 Zeeshan Ali Khan & zbus contributors

<a id="notice-a0060"></a>
**A0060**

Copyright (c) 2026 Zeeshan Ali Khan & zcheapstr contributors

<a id="notice-a0061"></a>
**A0061**

(C) 2024 Trifecta Tech Foundation

<a id="notice-a0062"></a>
**A0062**

```text
Copyright 2016 Nicolas Silva

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

    http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
```

<a id="notice-a0063"></a>
**A0063**

Copyright Individual contributors

<a id="notice-a0064"></a>
**A0064**

```text
Copyright 2016 Maik Klein

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

    http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
```

<a id="notice-a0065"></a>
**A0065**

```text
Copyright 2020 Yoshua Wuyts

   Licensed under the Apache License, Version 2.0 (the "License");
   you may not use this file except in compliance with the License.
   You may obtain a copy of the License at

       http://www.apache.org/licenses/LICENSE-2.0

   Unless required by applicable law or agreed to in writing, software
   distributed under the License is distributed on an "AS IS" BASIS,
   WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
   See the License for the specific language governing permissions and
   limitations under the License.
```

<a id="notice-a0066"></a>
**A0066**

Copyright 2023 Kirill Chibisov

<a id="notice-a0067"></a>
**A0067**

```text
Copyright 2017-2023 Maik Klein, Maja Kądziołka

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

    http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
```

<a id="notice-a0068"></a>
**A0068**

```text
Copyright [2017] [Maik Klein]

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

    http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
```

<a id="notice-a0069"></a>
**A0069**

```text
Copyright 2019 Fontations Developers

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

    http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
```

<a id="notice-a0070"></a>
**A0070**

```text
Copyright (c) 2016 Alex Crichton
Copyright (c) 2017 The Tokio Authors
```

<a id="notice-a0071"></a>
**A0071**

Copyright 2021 Traverse Research B.V.

<a id="notice-a0072"></a>
**A0072**

```text
Copyright 2019 Nicolas Silva

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

    http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
```

<a id="notice-a0073"></a>
**A0073**

Copyright (c) 2017-2018 Junji Takakura

<a id="notice-a0074"></a>
**A0074**

Copyright [2015] [Dan Burkert]

<a id="notice-a0075"></a>
**A0075**

Copyright 2023 Notify Contributors

<a id="notice-a0076"></a>
**A0076**

Copyright 2019 The CryptoCorrosion Contributors

<a id="notice-a0077"></a>
**A0077**

```text
APPENDIX: How to apply the Apache License to your work.

   To apply the Apache License to your work, attach the following
   boilerplate notice, with the fields enclosed by brackets "[]"
   replaced with your own identifying information. (Don't include
   the brackets!)  The text should be enclosed in the appropriate
   comment syntax for the file format. We also recommend that a
   file or class name and description of purpose be included on the
   same "printed page" as the copyright notice for easier
   identification within third-party archives.
```

<a id="notice-a0078"></a>
**A0078**

```text
Copyright 2015 Nicholas Allegra (comex).

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

    http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
```

<a id="notice-a0079"></a>
**A0079**

Copyright 2022 The transpose developers

<a id="notice-a0080"></a>
**A0080**

Copyright 2017-NOW Actix Team

<a id="notice-a0081"></a>
**A0081**

Copyright 2021 The Unicode-rs Developers

<a id="notice-a0082"></a>
**A0082**

Copyright 2023 Bincode

<a id="notice-a0083"></a>
**A0083**

Copyright 2023 dAxpeDDa

<a id="notice-a0084"></a>
**A0084**

```text
Copyright (c) 2015-2022 Amod Malviya

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

	http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
```

<a id="notice-a0085"></a>
**A0085**

Copyright 2022-2023 John Nunley

<a id="notice-a0086"></a>
**A0086**

Copyright 2023 The Fuchsia Authors

<a id="notice-a0087"></a>
**A0087**

Copyright 2024 Radzivon Bartoshyk

<a id="notice-a0088"></a>
**A0088**

Copyright 2024 Jacob Pratt et al.

<a id="notice-a0089"></a>
**A0089**

Copyright 2023 Jacob Pratt et al.

<a id="notice-a0090"></a>
**A0090**

```text
--- LLVM Exceptions to the Apache 2.0 License ----

As an exception, if, as a result of your compiling your source code, portions
of this Software are embedded into an Object form of such source code, you
may redistribute such embedded portions in such Object form without complying
with the conditions of Sections 4(a), 4(b) and 4(d) of the License.

In addition, if you combine or link compiled forms of this Software with
software that is licensed under the GPLv2 ("Combined Software") and if a
court of competent jurisdiction determines that the patent provision (Section
3), the indemnity provision (Section 9) or other Section of the License
conflicts with the conditions of the GPLv2, you may retroactively and
prospectively choose to deem waived or otherwise exclude such Section(s) of
the License, but only in their entirety and only with respect to the Combined
Software.
```

<a id="notice-a0091"></a>
**A0091**

```text
Copyright (c) 2019 Nick Fitzgerald, 2021 Yuki Okushi
All rights reserved.
```

<a id="notice-a0092"></a>
**A0092**

```text
Copyright (c) 2018, Daniel Wagner-Hall
All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:

* Redistributions of source code must retain the above copyright notice, this
  list of conditions and the following disclaimer.

* Redistributions in binary form must reproduce the above copyright notice,
  this list of conditions and the following disclaimer in the documentation
  and/or other materials provided with the distribution.

* Neither the name of num_enum nor the names of its
  contributors may be used to endorse or promote products derived from
  this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE
FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER
CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY,
OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

<a id="notice-a0093"></a>
**A0093**

```text
Copyright 2019 The Fuchsia Authors.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are
met:

   * Redistributions of source code must retain the above copyright
notice, this list of conditions and the following disclaimer.
   * Redistributions in binary form must reproduce the above
copyright notice, this list of conditions and the following disclaimer
in the documentation and/or other materials provided with the
distribution.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
OWNER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

<a id="notice-a0094"></a>
**A0094**

```text
rust-lang/libm as a whole is available for use under the MIT license:

------------------------------------------------------------------------------
Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
------------------------------------------------------------------------------

This Rust library contains the following copyrights:

    Copyright (c) 2018 Jorge Aparicio

Portions of this software are derived from third-party works licensed under
terms compatible with the above MIT license:

* musl libc https://www.musl-libc.org/. This library contains the following
  copyright:

      Copyright © 2005-2020 Rich Felker, et al.

* The CORE-MATH project https://core-math.gitlabpages.inria.fr/. CORE-MATH
  routines are available under the MIT license on a per-file basis.

The musl libc COPYRIGHT file also includes the following notice relevant to
math portions of the library:

------------------------------------------------------------------------------
Much of the math library code (src/math/* and src/complex/*) is
Copyright © 1993,2004 Sun Microsystems or
Copyright © 2003-2011 David Schultz or
Copyright © 2003-2009 Steven G. Kargl or
Copyright © 2003-2009 Bruce D. Evans or
Copyright © 2008 Stephen L. Moshier or
Copyright © 2017-2018 Arm Limited
and labelled as such in comments in the individual source files. All
have been licensed under extremely permissive terms.
------------------------------------------------------------------------------
```

<a id="notice-a0095"></a>
**A0095**

Copyright (c) 2018 Tom Kaitchuck

<a id="notice-a0096"></a>
**A0096**

Copyright (c) 2015 Andrew Gallant

<a id="notice-a0097"></a>
**A0097**

Copyright (c) 2013 Nicolas Silva

<a id="notice-a0098"></a>
**A0098**

Copyright (c) Individual contributors

<a id="notice-a0099"></a>
**A0099**

Copyright (c) Ulrik Sverdrup "bluss" 2015-2023

<a id="notice-a0100"></a>
**A0100**

Copyright 2019 as-raw-xcb-connection Contributers

<a id="notice-a0101"></a>
**A0101**

Copyright (c) 2016 ASH

<a id="notice-a0102"></a>
**A0102**

Copyright (c) 2020 Yoshua Wuyts

<a id="notice-a0103"></a>
**A0103**

Copyright (c) 2018 Josh Stone

<a id="notice-a0104"></a>
**A0104**

Copyright (c) 2015 Alice Maz

<a id="notice-a0105"></a>
**A0105**

Copyright (c) 2025 Alice Maz, Marshall Pierce

<a id="notice-a0106"></a>
**A0106**

Copyright (c) 2026 The Rust Project Developers

<a id="notice-a0107"></a>
**A0107**

Copyright (c) 2023 The Rust Project Developers

<a id="notice-a0108"></a>
**A0108**

Copyright (c) 2017 Loïc Damien

<a id="notice-a0109"></a>
**A0109**

Copyright (c) 2014 The Rust Project Developers

<a id="notice-a0110"></a>
**A0110**

Copyright (c) 2016 The roaring-rs developers.

<a id="notice-a0111"></a>
**A0111**

Copyright (c) 2019 Nick Fitzgerald

<a id="notice-a0112"></a>
**A0112**

```text
MIT License

Copyright (c) 2019 Daniel "Lokathor" Gee.

Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice (including the next paragraph) shall be included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
```

<a id="notice-a0113"></a>
**A0113**

Copyright (c) 2014 Alex Crichton

<a id="notice-a0114"></a>
**A0114**

Copyright (c) 2012-2013 Mozilla Foundation

<a id="notice-a0115"></a>
**A0115**

Copyright (c) 2015 The cobs.rs Developers

<a id="notice-a0116"></a>
**A0116**

Copyright (c) 2018 Sam Rijs, Alex Crichton and contributors

<a id="notice-a0117"></a>
**A0117**

Copyright (c) 2019 The Crossbeam Project Developers

<a id="notice-a0118"></a>
**A0118**

Copyright (c) 2024 Jacob Pratt et al.

<a id="notice-a0119"></a>
**A0119**

Copyright (c) 2020 Olivier Goffart <ogoffart@sixtyfps.io>

<a id="notice-a0120"></a>
**A0120**

Copyright (c) 2020 Ashish Myles and contributors

<a id="notice-a0121"></a>
**A0121**

Copyright (c) 2015

<a id="notice-a0122"></a>
**A0122**

Copyright (c) 2017-2023 Maik Klein, Maja Kądziołka

<a id="notice-a0123"></a>
**A0123**

Copyright (c) 2017 Maik Klein

<a id="notice-a0124"></a>
**A0124**

Copyright (c) 2016--2023

<a id="notice-a0125"></a>
**A0125**

Copyright (c) 2014 Chris Wong

<a id="notice-a0126"></a>
**A0126**

Copyright (c) 2015 The rust-openssl-verify Developers

<a id="notice-a0127"></a>
**A0127**

Copyright (c) 2018 Raph Levien

<a id="notice-a0128"></a>
**A0128**

Copyright (c) 2026 The Fearless SIMD authors

<a id="notice-a0129"></a>
**A0129**

Copyright (c) 2015-2017

<a id="notice-a0130"></a>
**A0130**

Copyright (c) 2014-2026 Alex Crichton

<a id="notice-a0131"></a>
**A0131**

Copyright (c) 2019 Fontations Developers

<a id="notice-a0132"></a>
**A0132**

Copyright 2024 the Parley Authors

<a id="notice-a0133"></a>
**A0133**

Copyright (c) 2017 The foreign-types Developers

<a id="notice-a0134"></a>
**A0134**

Copyright (c) 2013-2016 The rust-url developers

<a id="notice-a0135"></a>
**A0135**

```text
Copyright (c) 2018-2025 The rust-random Project Developers
Copyright (c) 2014 The Rust Project Developers
```

<a id="notice-a0136"></a>
**A0136**

```text
Copyright (c) 2018-2026 The rust-random Project Developers
Copyright (c) 2014 The Rust Project Developers
```

<a id="notice-a0137"></a>
**A0137**

Copyright (c) 2015 The Rust Project Developers

<a id="notice-a0138"></a>
**A0138**

Copyright 2025 the Vello Authors

<a id="notice-a0139"></a>
**A0139**

Copyright (c) 2021 Traverse Research B.V.

<a id="notice-a0140"></a>
**A0140**

Copyright (c) 2019 Nicolas Silva

<a id="notice-a0141"></a>
**A0141**

Copyright (c) 2018 Jorge Aparicio

<a id="notice-a0142"></a>
**A0142**

Copyright (c) 2016 Amanieu d'Antras

<a id="notice-a0143"></a>
**A0143**

Copyright (c) 2017 Jorge Aparicio

<a id="notice-a0144"></a>
**A0144**

```text
Copyright (c) 2013-2014 The Rust Project Developers.
Copyright (c) 2015-2020 The rust-hex Developers
```

<a id="notice-a0145"></a>
**A0145**

Copyright (c) 2013-2025 The rust-url developers

<a id="notice-a0146"></a>
**A0146**

Copyright (c) The rust-url developers

<a id="notice-a0147"></a>
**A0147**

Copyright (c) 2016 Martin Mroz

<a id="notice-a0148"></a>
**A0148**

Copyright (c) 2016--2017

<a id="notice-a0149"></a>
**A0149**

Copyright (c) 2023 Noah Hüsser and Dominik Böhi

<a id="notice-a0150"></a>
**A0150**

Copyright (c) 2015 The rust-jni-sys Developers

<a id="notice-a0151"></a>
**A0151**

Copyright (c) The Rust Project Developers

<a id="notice-a0152"></a>
**A0152**

Copyright (c) 2020 Project Developers

<a id="notice-a0153"></a>
**A0153**

Copyright (c) 2016 The Rust Project Developers

<a id="notice-a0154"></a>
**A0154**

Copyright (c) 2019 Nick Fitzgerald, 2021 Yuki Okushi

<a id="notice-a0155"></a>
**A0155**

```text
Copyright (c) 2020 Yevhenii Reizner
Copyright (c) 2015 Dan Burkert
```

<a id="notice-a0156"></a>
**A0156**

Copyright 2018 Parity Technologies (UK) Ltd.

<a id="notice-a0157"></a>
**A0157**

Copyright (c) 2023 Notify Contributors

<a id="notice-a0158"></a>
**A0158**

Copyright (c) Jacob Pratt

<a id="notice-a0159"></a>
**A0159**

Copyright (c) 2015 The Gimli Developers

<a id="notice-a0160"></a>
**A0160**

Copyright (c) 2015 Jonathan Reem

<a id="notice-a0161"></a>
**A0161**

Copyright 2020 the Parley Authors

<a id="notice-a0162"></a>
**A0162**

Copyright (c) 2017 Plain contributors

<a id="notice-a0163"></a>
**A0163**

Copyright (c) 2015 nwin

<a id="notice-a0164"></a>
**A0164**

Copyright (c) 2019 Embark Studios

<a id="notice-a0165"></a>
**A0165**

Copyright (c) 2020-2021 Joshua Barretto

<a id="notice-a0166"></a>
**A0166**

Copyright (c) 2023 Jacob Pratt et al.

<a id="notice-a0167"></a>
**A0167**

Copyright (c) 2019 The CryptoCorrosion Contributors

<a id="notice-a0168"></a>
**A0168**

Copyright (c) 2014 Huon Wilson

<a id="notice-a0169"></a>
**A0169**

Copyright (c) 2015 The quick-error Developers

<a id="notice-a0170"></a>
**A0170**

```text
Copyright 2018 Developers of the Rand project
Copyright (c) 2014 The Rust Project Developers
```

<a id="notice-a0171"></a>
**A0171**

Copyright (c) 2022 Eyal Kalderon

<a id="notice-a0172"></a>
**A0172**

Copyright (c) 2017 RON developers

<a id="notice-a0173"></a>
**A0173**

Copyright (c) 2018 Yevhenii Reizner

<a id="notice-a0174"></a>
**A0174**

Copyright (c) 2015 The RustFFT Developers

<a id="notice-a0175"></a>
**A0175**

Copyright (c) 2017 Andrew Gallant

<a id="notice-a0176"></a>
**A0176**

Copyright (c) 2016-2019 Ulrik Sverdrup "bluss" and scopeguard developers

<a id="notice-a0177"></a>
**A0177**

Copyright (c) 2015 Nicholas Allegra (comex).

<a id="notice-a0178"></a>
**A0178**

Copyright (c) 2017 tokio-jsonrpc developers

<a id="notice-a0179"></a>
**A0179**

Copyright (c) 2018 The Servo Project Developers

<a id="notice-a0180"></a>
**A0180**

Copyright (c) 2017 Robert Grosse

<a id="notice-a0181"></a>
**A0181**

Copyright (c) 2017 Nikolai Vazquez

<a id="notice-a0182"></a>
**A0182**

Copyright (c) 2021 1Password

<a id="notice-a0183"></a>
**A0183**

Copyright (c) 2015 Steven Allen

<a id="notice-a0184"></a>
**A0184**

Copyright (c) Jacob Pratt et al.

<a id="notice-a0185"></a>
**A0185**

Copyright (c) 2022 The transpose Developers

<a id="notice-a0186"></a>
**A0186**

```text
Copyright (c) 2022 Jacob Brown

Permission is hereby granted, free of charge, to any
person obtaining a copy of this software and associated
documentation files (the "Software"), to deal in the
Software without restriction, including without
limitation the rights to use, copy, modify, merge,
publish, distribute, sublicense, and/or sell copies of
the Software, and to permit persons to whom the Software
is furnished to do so, subject to the following
conditions:

The above copyright notice and this permission notice
shall be included in all copies or substantial portions
of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF
ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED
TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A
PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT
SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION
OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR
IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
DEALINGS IN THE SOFTWARE.

---

Permission is hereby granted, free of charge, to any
person obtaining a copy of this software and associated
documentation files (the "Software"), to deal in the
Software without restriction, including without
limitation the rights to use, copy, modify, merge,
publish, distribute, sublicense, and/or sell copies of
the Software, and to permit persons to whom the Software
is furnished to do so, subject to the following
conditions:

The above copyright notice and this permission notice
shall be included in all copies or substantial portions
of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF
ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED
TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A
PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT
SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION
OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR
IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
DEALINGS IN THE SOFTWARE.

---

Copyright (c) 2017-NOW Actix Team

Permission is hereby granted, free of charge, to any
person obtaining a copy of this software and associated
documentation files (the "Software"), to deal in the
Software without restriction, including without
limitation the rights to use, copy, modify, merge,
publish, distribute, sublicense, and/or sell copies of
the Software, and to permit persons to whom the Software
is furnished to do so, subject to the following
conditions:

The above copyright notice and this permission notice
shall be included in all copies or substantial portions
of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF
ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED
TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A
PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT
SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION
OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR
IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
DEALINGS IN THE SOFTWARE.
```

<a id="notice-a0187"></a>
**A0187**

Copyright (c) 2023 Hack Ink

<a id="notice-a0188"></a>
**A0188**

Copyright (c) 2019 Manish Goregaokar

<a id="notice-a0189"></a>
**A0189**

Copyright (c) 2023 Bincode

<a id="notice-a0190"></a>
**A0190**

Copyright Mozilla Foundation

<a id="notice-a0191"></a>
**A0191**

Copyright (c) 2016 Joe Wilm

<a id="notice-a0192"></a>
**A0192**

```text
Copyright (c) 2014 The Rust Project Developers
Copyright (c) 2018 Ashley Mannix, Christopher Armstrong, Dylan DPC, Hunar Roop Kahlon
```

<a id="notice-a0193"></a>
**A0193**

Copyright 2020 the Vello Authors

<a id="notice-a0194"></a>
**A0194**

Copyright (c) 2017-2018 Sergio Benitez

<a id="notice-a0195"></a>
**A0195**

Copyright (c) 2023 dAxpeDDa

<a id="notice-a0196"></a>
**A0196**

Copyright (c) 2015-2022 Amod Malviya

<a id="notice-a0197"></a>
**A0197**

Copyright (c) HeroicKatora 2020

<a id="notice-a0198"></a>
**A0198**

Copyright (c) 2019 Ivan Molodetskikh

<a id="notice-a0199"></a>
**A0199**

Copyright 2019 x11rb Contributers

<a id="notice-a0200"></a>
**A0200**

Copyright (c) 2022-2023 John Nunley

<a id="notice-a0201"></a>
**A0201**

Copyright (c) zune-image developers

<a id="notice-a0202"></a>
**A0202**

Copyright (c) 2016 Johann Tuffe

<a id="notice-a0203"></a>
**A0203**

Copyright (c) 2019 Osspial

<a id="notice-a0204"></a>
**A0204**

Copyright (c) 2022 The Arboard contributors

<a id="notice-a0205"></a>
**A0205**

Copyright (c) 2022 Tait Hoyem <tait@tait.tech>

<a id="notice-a0206"></a>
**A0206**

```text
===============================================================================

Copyright (c) 2016 Alex Crichton
Copyright (c) 2017 The Tokio Authors

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

	http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.

===============================================================================

Copyright (c) 2016 Alex Crichton
Copyright (c) 2017 The Tokio Authors
```

<a id="notice-a0207"></a>
**A0207**

```text
matching.go
https://creativecommons.org/licenses/by/3.0/legalcode

Creative Commons Legal Code

Attribution 3.0 Unported

    CREATIVE COMMONS CORPORATION IS NOT A LAW FIRM AND DOES NOT PROVIDE
    LEGAL SERVICES. DISTRIBUTION OF THIS LICENSE DOES NOT CREATE AN
    ATTORNEY-CLIENT RELATIONSHIP. CREATIVE COMMONS PROVIDES THIS
    INFORMATION ON AN "AS-IS" BASIS. CREATIVE COMMONS MAKES NO WARRANTIES
    REGARDING THE INFORMATION PROVIDED, AND DISCLAIMS LIABILITY FOR
    DAMAGES RESULTING FROM ITS USE.

License

THE WORK (AS DEFINED BELOW) IS PROVIDED UNDER THE TERMS OF THIS CREATIVE
COMMONS PUBLIC LICENSE ("CCPL" OR "LICENSE"). THE WORK IS PROTECTED BY
COPYRIGHT AND/OR OTHER APPLICABLE LAW. ANY USE OF THE WORK OTHER THAN AS
AUTHORIZED UNDER THIS LICENSE OR COPYRIGHT LAW IS PROHIBITED.

BY EXERCISING ANY RIGHTS TO THE WORK PROVIDED HERE, YOU ACCEPT AND AGREE
TO BE BOUND BY THE TERMS OF THIS LICENSE. TO THE EXTENT THIS LICENSE MAY
BE CONSIDERED TO BE A CONTRACT, THE LICENSOR GRANTS YOU THE RIGHTS
CONTAINED HERE IN CONSIDERATION OF YOUR ACCEPTANCE OF SUCH TERMS AND
CONDITIONS.

1. Definitions

 a. "Adaptation" means a work based upon the Work, or upon the Work and
    other pre-existing works, such as a translation, adaptation,
    derivative work, arrangement of music or other alterations of a
    literary or artistic work, or phonogram or performance and includes
    cinematographic adaptations or any other form in which the Work may be
    recast, transformed, or adapted including in any form recognizably
    derived from the original, except that a work that constitutes a
    Collection will not be considered an Adaptation for the purpose of
    this License. For the avoidance of doubt, where the Work is a musical
    work, performance or phonogram, the synchronization of the Work in
    timed-relation with a moving image ("synching") will be considered an
    Adaptation for the purpose of this License.
 b. "Collection" means a collection of literary or artistic works, such as
    encyclopedias and anthologies, or performances, phonograms or
    broadcasts, or other works or subject matter other than works listed
    in Section 1(f) below, which, by reason of the selection and
    arrangement of their contents, constitute intellectual creations, in
    which the Work is included in its entirety in unmodified form along
    with one or more other contributions, each constituting separate and
    independent works in themselves, which together are assembled into a
    collective whole. A work that constitutes a Collection will not be
    considered an Adaptation (as defined above) for the purposes of this
    License.
 c. "Distribute" means to make available to the public the original and
    copies of the Work or Adaptation, as appropriate, through sale or
    other transfer of ownership.
 d. "Licensor" means the individual, individuals, entity or entities that
    offer(s) the Work under the terms of this License.
 e. "Original Author" means, in the case of a literary or artistic work,
    the individual, individuals, entity or entities who created the Work
    or if no individual or entity can be identified, the publisher; and in
    addition (i) in the case of a performance the actors, singers,
    musicians, dancers, and other persons who act, sing, deliver, declaim,
    play in, interpret or otherwise perform literary or artistic works or
    expressions of folklore; (ii) in the case of a phonogram the producer
    being the person or legal entity who first fixes the sounds of a
    performance or other sounds; and, (iii) in the case of broadcasts, the
    organization that transmits the broadcast.
 f. "Work" means the literary and/or artistic work offered under the terms
    of this License including without limitation any production in the
    literary, scientific and artistic domain, whatever may be the mode or
    form of its expression including digital form, such as a book,
    pamphlet and other writing; a lecture, address, sermon or other work
    of the same nature; a dramatic or dramatico-musical work; a
    choreographic work or entertainment in dumb show; a musical
    composition with or without words; a cinematographic work to which are
    assimilated works expressed by a process analogous to cinematography;
    a work of drawing, painting, architecture, sculpture, engraving or
    lithography; a photographic work to which are assimilated works
    expressed by a process analogous to photography; a work of applied
    art; an illustration, map, plan, sketch or three-dimensional work
    relative to geography, topography, architecture or science; a
    performance; a broadcast; a phonogram; a compilation of data to the
    extent it is protected as a copyrightable work; or a work performed by
    a variety or circus performer to the extent it is not otherwise
    considered a literary or artistic work.
 g. "You" means an individual or entity exercising rights under this
    License who has not previously violated the terms of this License with
    respect to the Work, or who has received express permission from the
    Licensor to exercise rights under this License despite a previous
    violation.
 h. "Publicly Perform" means to perform public recitations of the Work and
    to communicate to the public those public recitations, by any means or
    process, including by wire or wireless means or public digital
    performances; to make available to the public Works in such a way that
    members of the public may access these Works from a place and at a
    place individually chosen by them; to perform the Work to the public
    by any means or process and the communication to the public of the
    performances of the Work, including by public digital performance; to
    broadcast and rebroadcast the Work by any means including signs,
    sounds or images.
 i. "Reproduce" means to make copies of the Work by any means including
    without limitation by sound or visual recordings and the right of
    fixation and reproducing fixations of the Work, including storage of a
    protected performance or phonogram in digital form or other electronic
    medium.

2. Fair Dealing Rights. Nothing in this License is intended to reduce,
limit, or restrict any uses free from copyright or rights arising from
limitations or exceptions that are provided for in connection with the
copyright protection under copyright law or other applicable laws.

3. License Grant. Subject to the terms and conditions of this License,
Licensor hereby grants You a worldwide, royalty-free, non-exclusive,
perpetual (for the duration of the applicable copyright) license to
exercise the rights in the Work as stated below:

 a. to Reproduce the Work, to incorporate the Work into one or more
    Collections, and to Reproduce the Work as incorporated in the
    Collections;
 b. to create and Reproduce Adaptations provided that any such Adaptation,
    including any translation in any medium, takes reasonable steps to
    clearly label, demarcate or otherwise identify that changes were made
    to the original Work. For example, a translation could be marked "The
    original work was translated from English to Spanish," or a
    modification could indicate "The original work has been modified.";
 c. to Distribute and Publicly Perform the Work including as incorporated
    in Collections; and,
 d. to Distribute and Publicly Perform Adaptations.
 e. For the avoidance of doubt:

     i. Non-waivable Compulsory License Schemes. In those jurisdictions in
        which the right to collect royalties through any statutory or
        compulsory licensing scheme cannot be waived, the Licensor
        reserves the exclusive right to collect such royalties for any
        exercise by You of the rights granted under this License;
    ii. Waivable Compulsory License Schemes. In those jurisdictions in
        which the right to collect royalties through any statutory or
        compulsory licensing scheme can be waived, the Licensor waives the
        exclusive right to collect such royalties for any exercise by You
        of the rights granted under this License; and,
   iii. Voluntary License Schemes. The Licensor waives the right to
        collect royalties, whether individually or, in the event that the
        Licensor is a member of a collecting society that administers
        voluntary licensing schemes, via that society, from any exercise
        by You of the rights granted under this License.

The above rights may be exercised in all media and formats whether now
known or hereafter devised. The above rights include the right to make
such modifications as are technically necessary to exercise the rights in
other media and formats. Subject to Section 8(f), all rights not expressly
granted by Licensor are hereby reserved.

4. Restrictions. The license granted in Section 3 above is expressly made
subject to and limited by the following restrictions:

 a. You may Distribute or Publicly Perform the Work only under the terms
    of this License. You must include a copy of, or the Uniform Resource
    Identifier (URI) for, this License with every copy of the Work You
    Distribute or Publicly Perform. You may not offer or impose any terms
    on the Work that restrict the terms of this License or the ability of
    the recipient of the Work to exercise the rights granted to that
    recipient under the terms of the License. You may not sublicense the
    Work. You must keep intact all notices that refer to this License and
    to the disclaimer of warranties with every copy of the Work You
    Distribute or Publicly Perform. When You Distribute or Publicly
    Perform the Work, You may not impose any effective technological
    measures on the Work that restrict the ability of a recipient of the
    Work from You to exercise the rights granted to that recipient under
    the terms of the License. This Section 4(a) applies to the Work as
    incorporated in a Collection, but this does not require the Collection
    apart from the Work itself to be made subject to the terms of this
    License. If You create a Collection, upon notice from any Licensor You
    must, to the extent practicable, remove from the Collection any credit
    as required by Section 4(b), as requested. If You create an
    Adaptation, upon notice from any Licensor You must, to the extent
    practicable, remove from the Adaptation any credit as required by
    Section 4(b), as requested.
 b. If You Distribute, or Publicly Perform the Work or any Adaptations or
    Collections, You must, unless a request has been made pursuant to
    Section 4(a), keep intact all copyright notices for the Work and
    provide, reasonable to the medium or means You are utilizing: (i) the
    name of the Original Author (or pseudonym, if applicable) if supplied,
    and/or if the Original Author and/or Licensor designate another party
    or parties (e.g., a sponsor institute, publishing entity, journal) for
    attribution ("Attribution Parties") in Licensor's copyright notice,
    terms of service or by other reasonable means, the name of such party
    or parties; (ii) the title of the Work if supplied; (iii) to the
    extent reasonably practicable, the URI, if any, that Licensor
    specifies to be associated with the Work, unless such URI does not
    refer to the copyright notice or licensing information for the Work;
    and (iv) , consistent with Section 3(b), in the case of an Adaptation,
    a credit identifying the use of the Work in the Adaptation (e.g.,
    "French translation of the Work by Original Author," or "Screenplay
    based on original Work by Original Author"). The credit required by
    this Section 4 (b) may be implemented in any reasonable manner;
    provided, however, that in the case of a Adaptation or Collection, at
    a minimum such credit will appear, if a credit for all contributing
    authors of the Adaptation or Collection appears, then as part of these
    credits and in a manner at least as prominent as the credits for the
    other contributing authors. For the avoidance of doubt, You may only
    use the credit required by this Section for the purpose of attribution
    in the manner set out above and, by exercising Your rights under this
    License, You may not implicitly or explicitly assert or imply any
    connection with, sponsorship or endorsement by the Original Author,
    Licensor and/or Attribution Parties, as appropriate, of You or Your
    use of the Work, without the separate, express prior written
    permission of the Original Author, Licensor and/or Attribution
    Parties.
 c. Except as otherwise agreed in writing by the Licensor or as may be
    otherwise permitted by applicable law, if You Reproduce, Distribute or
    Publicly Perform the Work either by itself or as part of any
    Adaptations or Collections, You must not distort, mutilate, modify or
    take other derogatory action in relation to the Work which would be
    prejudicial to the Original Author's honor or reputation. Licensor
    agrees that in those jurisdictions (e.g. Japan), in which any exercise
    of the right granted in Section 3(b) of this License (the right to
    make Adaptations) would be deemed to be a distortion, mutilation,
    modification or other derogatory action prejudicial to the Original
    Author's honor and reputation, the Licensor will waive or not assert,
    as appropriate, this Section, to the fullest extent permitted by the
    applicable national law, to enable You to reasonably exercise Your
    right under Section 3(b) of this License (right to make Adaptations)
    but not otherwise.

5. Representations, Warranties and Disclaimer

UNLESS OTHERWISE MUTUALLY AGREED TO BY THE PARTIES IN WRITING, LICENSOR
OFFERS THE WORK AS-IS AND MAKES NO REPRESENTATIONS OR WARRANTIES OF ANY
KIND CONCERNING THE WORK, EXPRESS, IMPLIED, STATUTORY OR OTHERWISE,
INCLUDING, WITHOUT LIMITATION, WARRANTIES OF TITLE, MERCHANTIBILITY,
FITNESS FOR A PARTICULAR PURPOSE, NONINFRINGEMENT, OR THE ABSENCE OF
LATENT OR OTHER DEFECTS, ACCURACY, OR THE PRESENCE OF ABSENCE OF ERRORS,
WHETHER OR NOT DISCOVERABLE. SOME JURISDICTIONS DO NOT ALLOW THE EXCLUSION
OF IMPLIED WARRANTIES, SO SUCH EXCLUSION MAY NOT APPLY TO YOU.

6. Limitation on Liability. EXCEPT TO THE EXTENT REQUIRED BY APPLICABLE
LAW, IN NO EVENT WILL LICENSOR BE LIABLE TO YOU ON ANY LEGAL THEORY FOR
ANY SPECIAL, INCIDENTAL, CONSEQUENTIAL, PUNITIVE OR EXEMPLARY DAMAGES
ARISING OUT OF THIS LICENSE OR THE USE OF THE WORK, EVEN IF LICENSOR HAS
BEEN ADVISED OF THE POSSIBILITY OF SUCH DAMAGES.

7. Termination

 a. This License and the rights granted hereunder will terminate
    automatically upon any breach by You of the terms of this License.
    Individuals or entities who have received Adaptations or Collections
    from You under this License, however, will not have their licenses
    terminated provided such individuals or entities remain in full
    compliance with those licenses. Sections 1, 2, 5, 6, 7, and 8 will
    survive any termination of this License.
 b. Subject to the above terms and conditions, the license granted here is
    perpetual (for the duration of the applicable copyright in the Work).
    Notwithstanding the above, Licensor reserves the right to release the
    Work under different license terms or to stop distributing the Work at
    any time; provided, however that any such election will not serve to
    withdraw this License (or any other license that has been, or is
    required to be, granted under the terms of this License), and this
    License will continue in full force and effect unless terminated as
    stated above.

8. Miscellaneous

 a. Each time You Distribute or Publicly Perform the Work or a Collection,
    the Licensor offers to the recipient a license to the Work on the same
    terms and conditions as the license granted to You under this License.
 b. Each time You Distribute or Publicly Perform an Adaptation, Licensor
    offers to the recipient a license to the original Work on the same
    terms and conditions as the license granted to You under this License.
 c. If any provision of this License is invalid or unenforceable under
    applicable law, it shall not affect the validity or enforceability of
    the remainder of the terms of this License, and without further action
    by the parties to this agreement, such provision shall be reformed to
    the minimum extent necessary to make such provision valid and
    enforceable.
 d. No term or provision of this License shall be deemed waived and no
    breach consented to unless such waiver or consent shall be in writing
    and signed by the party to be charged with such waiver or consent.
 e. This License constitutes the entire agreement between the parties with
    respect to the Work licensed here. There are no understandings,
    agreements or representations with respect to the Work not specified
    here. Licensor shall not be bound by any additional provisions that
    may appear in any communication from You. This License may not be
    modified without the mutual written agreement of the Licensor and You.
 f. The rights granted under, and the subject matter referenced, in this
    License were drafted utilizing the terminology of the Berne Convention
    for the Protection of Literary and Artistic Works (as amended on
    September 28, 1979), the Rome Convention of 1961, the WIPO Copyright
    Treaty of 1996, the WIPO Performances and Phonograms Treaty of 1996
    and the Universal Copyright Convention (as revised on July 24, 1971).
    These rights and subject matter take effect in the relevant
    jurisdiction in which the License terms are sought to be enforced
    according to the corresponding provisions of the implementation of
    those treaty provisions in the applicable national law. If the
    standard suite of rights granted under applicable copyright law
    includes additional rights not granted under this License, such
    additional rights are deemed to be included in the License; this
    License is not intended to restrict the license of any rights under
    applicable law.

Creative Commons Notice

    Creative Commons is not a party to this License, and makes no warranty
    whatsoever in connection with the Work. Creative Commons will not be
    liable to You or any party on any legal theory for any damages
    whatsoever, including without limitation any general, special,
    incidental or consequential damages arising in connection to this
    license. Notwithstanding the foregoing two (2) sentences, if Creative
    Commons has expressly identified itself as the Licensor hereunder, it
    shall have all rights and obligations of Licensor.

    Except for the limited purpose of indicating to the public that the
    Work is licensed under the CCPL, Creative Commons does not authorize
    the use by either party of the trademark "Creative Commons" or any
    related trademark or logo of Creative Commons without the prior
    written consent of Creative Commons. Any permitted use will be in
    compliance with Creative Commons' then-current trademark usage
    guidelines, as may be published on its website or otherwise made
    available upon request from time to time. For the avoidance of doubt,
    this trademark restriction does not form part of this License.

    Creative Commons may be contacted at https://creativecommons.org/.

The Go Programming Language
https://golang.org/LICENSE

Copyright (c) 2009 The Go Authors. All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are
met:

   * Redistributions of source code must retain the above copyright
notice, this list of conditions and the following disclaimer.
   * Redistributions in binary form must reproduce the above
copyright notice, this list of conditions and the following disclaimer
in the documentation and/or other materials provided with the
distribution.
   * Neither the name of Google Inc. nor the names of its
contributors may be used to endorse or promote products derived from
this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
OWNER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

The Rust Programming Language
https://github.com/rust-lang/rust/blob/master/LICENSE-MIT

Permission is hereby granted, free of charge, to any
person obtaining a copy of this software and associated
documentation files (the "Software"), to deal in the
Software without restriction, including without
limitation the rights to use, copy, modify, merge,
publish, distribute, sublicense, and/or sell copies of
the Software, and to permit persons to whom the Software
is furnished to do so, subject to the following
conditions:

The above copyright notice and this permission notice
shall be included in all copies or substantial portions
of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF
ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED
TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A
PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT
SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION
OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR
IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
DEALINGS IN THE SOFTWARE.

The Rust Programming Language
https://github.com/rust-lang/rust/blob/master/LICENSE-APACHE
```

<a id="notice-a0208"></a>
**A0208**

```text
===============================================================================

Copyright 2014-2020 The Rust Project Developers

Licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
<LICENSE-MIT or http://opensource.org/licenses/MIT>, at your
option. All files in the project carrying such notice may not be
copied, modified, or distributed except according to those terms.
```

<a id="notice-a0209"></a>
**A0209**

Copyright © 1991-2026 Unicode, Inc.

<a id="notice-a0210"></a>
**A0210**

Copyright (c) 2019 Daniel "Lokathor" Gee.

<a id="notice-a0211"></a>
**A0211**

```text
zlib License

(C) zune-image developers
```

<a id="notice-a0212"></a>
**A0212**

```text
Copyright 2013-2014 RAD Game Tools and Valve Software
Copyright 2010-2014 Rich Geldreich and Tenacious Software LLC
Copyright (c) 2020 Frommi
Copyright (c) 2017-2024 oyvindln
```

<a id="notice-a0213"></a>
**A0213**

Copyright (c) 2020 Osspial

<a id="notice-a0214"></a>
**A0214**

Copyright (c) 2025 The gfx-rs developers

<a id="notice-a0215"></a>
**A0215**

Copyright (c) 2023 The gfx-rs developers

<a id="notice-a0216"></a>
**A0216**

Copyright (c) 2014 Ty Overby

<a id="notice-a0217"></a>
**A0217**

Copyright (c) Radzivon Bartoshyk. All rights reserved.

<a id="notice-a0218"></a>
**A0218**

Copyright (c) [2021] [Marvin Countryman]

<a id="notice-a0219"></a>
**A0219**

Copyright (c) 2021 Victor Koenders

<a id="notice-a0220"></a>
**A0220**

Copyright (c) 2018 myrrlyn (Alexander Payne)

<a id="notice-a0221"></a>
**A0221**

Copyright (c) 2018 Victor Berger

<a id="notice-a0222"></a>
**A0222**

```text
Rust-chrono is dual-licensed under The MIT License [1] and
Apache 2.0 License [2]. Copyright (c) 2014--2026, Kang Seonghoon and
contributors.

Nota Bene: This is same as the Rust Project's own license.

[1]: <http://opensource.org/licenses/MIT>, which is reproduced below:

The MIT License (MIT)

Copyright (c) 2014, Kang Seonghoon.

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in
all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN
THE SOFTWARE.

[2]: <http://www.apache.org/licenses/LICENSE-2.0>, which is reproduced below:
```

<a id="notice-a0223"></a>
**A0223**

Copyright (c) 2015 Victor Berger

<a id="notice-a0224"></a>
**A0224**

Copyright (c) 2020 myrrlyn (Alexander Payne)

<a id="notice-a0225"></a>
**A0225**

Copyright 2017 The hidapi-rs Developers

<a id="notice-a0226"></a>
**A0226**

```text
rust-lang/libm as a whole is available for use under the MIT license:

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.

As a contributor, you agree that your code can be used under either the MIT
license or the Apache-2.0 license:

This Rust library contains the following copyrights:

    Copyright (c) 2018 Jorge Aparicio

Portions of this software are derived from third-party works licensed under
terms compatible with the above MIT license:

* musl libc https://www.musl-libc.org/. This library contains the following
  copyright:

      Copyright © 2005-2020 Rich Felker, et al.

* The CORE-MATH project https://core-math.gitlabpages.inria.fr/. CORE-MATH
  routines are available under the MIT license on a per-file basis.

The musl libc COPYRIGHT file also includes the following notice relevant to
math portions of the library:

Much of the math library code (src/math/* and src/complex/*) is
Copyright © 1993,2004 Sun Microsystems or
Copyright © 2003-2011 David Schultz or
Copyright © 2003-2009 Steven G. Kargl or
Copyright © 2003-2009 Bruce D. Evans or
Copyright © 2008 Stephen L. Moshier or
Copyright © 2017-2018 Arm Limited
and labelled as such in comments in the individual source files. All
have been licensed under extremely permissive terms.

Copyright notices are retained in src/* files where relevant.
```

<a id="notice-a0227"></a>
**A0227**

Copyright (c) 2019 kneecaw (Nika Layzell)

<a id="notice-a0228"></a>
**A0228**

```text
This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0. If a copy of
the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.
```

<a id="notice-a0229"></a>
**A0229**

Copyright (c) 2017 Elliot Linder <darfink@gmail.com>

<a id="notice-a0230"></a>
**A0230**

Copyright (c) 2015 Jake Goulding

<a id="notice-a0231"></a>
**A0231**

Copyright (c) 2015 Elinor Berger

<a id="notice-a0232"></a>
**A0232**

Copyright (c) Sean Cross

<a id="notice-a0233"></a>
**A0233**

basic-udev 0.1.3: the published crate and upstream repository omit a LICENSE file. Cargo package metadata declares MIT (OR Apache-2.0 for basic-udev) and names Sean Cross as author. This MIT text uses that author attribution; verify with upstream before redistribution.

<a id="notice-a0234"></a>
**A0234**

Copyright (c) Steven Sheldon

<a id="notice-a0235"></a>
**A0235**

Copyright (c) Mads Marquart

<a id="notice-a0236"></a>
**A0236**

```text
# License

The licensing of these crates is a bit complicated:
- The crates `objc2`, `block2`, `objc2-foundation` and `objc2-encode` are
  [currently][#23] licensed under [the MIT license][MIT].
- All other crates are trio-licensed under the [Zlib], [Apache-2.0] or [MIT]
  license, at your option.

Furthermore, the crates are (usually automatically) derived from Apple SDKs,
and that may have implications for licensing, see below for details.

[#23]: https://github.com/madsmtm/objc2/issues/23
[MIT]: https://opensource.org/license/MIT
[Zlib]: https://zlib.net/zlib_license.html
[Apache-2.0]: https://www.apache.org/licenses/LICENSE-2.0

## Apple SDKs

These crates are derived from Apple SDKs shipped with Xcode. You can obtain a
copy of the Xcode license at:

https://www.apple.com/legal/sla/docs/xcode.pdf

Or by typing `xcodebuild -license` in your terminal.

From reading the license, it is unclear whether distributing derived works
such as these crates are allowed?

But in any case, to practically use these crates, you will have to link, and
that only works when you have the correct Xcode SDK available to provide the
required `.tbd` files, which is why we choose to still use the normal SPDX
identifiers in the crates (Xcode is required to use the crates, and when using
Xcode you have already agreed to the Xcode license).
```

<a id="notice-a0237"></a>
**A0237**

LICENSE.md is the upstream repository licensing notice (it links to the MIT text rather than reproducing it). LICENSE-MIT is the full standard MIT text with attribution taken from Cargo package authors or, for generated objc2 subcrates, the repository author Mads Marquart. Legal review should confirm attribution before commercial redistribution.

<a id="notice-a0238"></a>
**A0238**

dispatch 0.2.0: the published crate and upstream repository omit a LICENSE file. Cargo package metadata declares MIT (OR Apache-2.0 for basic-udev) and names Steven Sheldon as author. This MIT text uses that author attribution; verify with upstream before redistribution.

<a id="notice-a0239"></a>
**A0239**

Copyright (c) Mads Marquart and Mary

<a id="notice-a0240"></a>
**A0240**

Copyright (c) 2018-2021 Emil Ernerfeldt <emil.ernerfeldt@gmail.com>

<a id="notice-a0241"></a>
**A0241**

Copyright (c) 2024 Rerun Technologies AB <opensource@rerun.io>

<a id="notice-a0242"></a>
**A0242**

Copyright (c) 2016 Prevoty, Inc. and jni-rs contributors

<a id="notice-a0243"></a>
**A0243**

Copyright (c) Mads Marquart and objc2 contributors

<a id="notice-a0244"></a>
**A0244**

```text
# License

The licensing in this repository is a bit complicated:
- The crates `objc2`, `block2`, `objc2-foundation` and `objc2-encode` are
  [currently][#23] licensed under [the MIT license][MIT].
- All other crates are trio-licensed under the [Zlib], [Apache-2.0] or [MIT]
  license, at your option.
- Some example code may be more restrictively licensed, see each example for
  details.

Furthermore, the crates are (usually automatically) derived from Apple SDKs,
and that may have implications for licensing, see below for details.

[#23]: https://github.com/madsmtm/objc2/issues/23
[MIT]: ./LICENSE-MIT.txt
[Zlib]: ./LICENSE-ZLIB.txt
[Apache-2.0]: ./LICENSE-APACHE.txt

## Apple SDKs

These crates are derived from Apple SDKs shipped with Xcode. You can obtain a
copy of the Xcode license at:

https://www.apple.com/legal/sla/docs/xcode.pdf

Or by typing `xcodebuild -license` in your terminal.

From reading the license, it is unclear whether distributing derived works
such as these crates are allowed?

But in any case, to practically use these crates, you will have to link, and
that only works when you have the correct Xcode SDK available to provide the
required `.tbd` files, which is why we choose to still use the normal SPDX
identifiers in the crates (Xcode is required to use the crates, and when using
Xcode you have already agreed to the Xcode license).
```

<a id="notice-a0245"></a>
**A0245**

Copyright (c) 2019 probe-rs

<a id="notice-a0246"></a>
**A0246**

Copyright (c) 2020 Philip Degarmo and other contributors

<a id="notice-a0247"></a>
**A0247**

```text
LICENSE:
        This project is triple-licensed under the MIT License, the Apache
        License, Version 2.0, and the GNU Lesser General Public License,
        Version 2.1+.

AUTHORS-MIT:
        Permission is hereby granted, free of charge, to any person obtaining a
        copy of this software and associated documentation files (the
        "Software"), to deal in the Software without restriction, including
        without limitation the rights to use, copy, modify, merge, publish,
        distribute, sublicense, and/or sell copies of the Software, and to
        permit persons to whom the Software is furnished to do so, subject to
        the following conditions:

        The above copyright notice and this permission notice shall be included
        in all copies or substantial portions of the Software.

        THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
        OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
        MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
        IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
        CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
        TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
        SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

AUTHORS-ASL:
        Licensed under the Apache License, Version 2.0 (the "License");
        you may not use this file except in compliance with the License.
        You may obtain a copy of the License at

                http://www.apache.org/licenses/LICENSE-2.0

        Unless required by applicable law or agreed to in writing, software
        distributed under the License is distributed on an "AS IS" BASIS,
        WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
        See the License for the specific language governing permissions and
        limitations under the License.

AUTHORS-LGPL:
        This program is free software; you can redistribute it and/or modify it
        under the terms of the GNU Lesser General Public License as published
        by the Free Software Foundation; either version 2.1 of the License, or
        (at your option) any later version.

        This program is distributed in the hope that it will be useful, but
        WITHOUT ANY WARRANTY; without even the implied warranty of
        MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU
        Lesser General Public License for more details.

        You should have received a copy of the GNU Lesser General Public License
        along with this program; If not, see <http://www.gnu.org/licenses/>.

COPYRIGHT: (ordered alphabetically)
        Copyright (C) 2017-2023 Red Hat, Inc.
        Copyright (C) 2019-2023 Microsoft Corporation
        Copyright (C) 2022-2023 David Rheinsberg

AUTHORS: (ordered alphabetically)
        Alex James <theracermaster@gmail.com>
        Ayush Singh <ayushsingh1325@gmail.com>
        Boris-Chengbiao Zhou <bobo1239@web.de>
        Bret Barkelew <bret@corthon.com>
        Christopher Zurcher <christopher.zurcher@microsoft.com>
        David Rheinsberg <david@readahead.eu>
        Dmitry Mostovenko <trueberserker@gmail.com>
        Hiroki Tokunaga <tokusan441@gmail.com>
        Joe Richey <joerichey@google.com>
        John Schock <joschock@microsoft.com>
        Michael Kubacki <michael.kubacki@microsoft.com>
        Oliver Smith-Denny <osde@microsoft.com>
        Richard Wiedenhöft <richard@wiedenhoeft.xyz>
        Rob Bradford <robert.bradford@intel.com>, <rbradford@rivosinc.com>
        Tom Gundersen <teg@jklm.no>
        Trevor Gross <tmgross@umich.edu>
```

<a id="notice-a0248"></a>
**A0248**

```text
LICENSE:
        This project is triple-licensed under the MIT License, the Apache
        License, Version 2.0, and the GNU Lesser General Public License,
        Version 2.1+.

AUTHORS-MIT:
        Permission is hereby granted, free of charge, to any person obtaining a
        copy of this software and associated documentation files (the
        "Software"), to deal in the Software without restriction, including
        without limitation the rights to use, copy, modify, merge, publish,
        distribute, sublicense, and/or sell copies of the Software, and to
        permit persons to whom the Software is furnished to do so, subject to
        the following conditions:

        The above copyright notice and this permission notice shall be included
        in all copies or substantial portions of the Software.

        THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
        OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
        MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
        IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
        CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
        TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
        SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

AUTHORS-ASL:
        Licensed under the Apache License, Version 2.0 (the "License");
        you may not use this file except in compliance with the License.
        You may obtain a copy of the License at

                http://www.apache.org/licenses/LICENSE-2.0

        Unless required by applicable law or agreed to in writing, software
        distributed under the License is distributed on an "AS IS" BASIS,
        WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
        See the License for the specific language governing permissions and
        limitations under the License.

AUTHORS-LGPL:
        This program is free software; you can redistribute it and/or modify it
        under the terms of the GNU Lesser General Public License as published
        by the Free Software Foundation; either version 2.1 of the License, or
        (at your option) any later version.

        This program is distributed in the hope that it will be useful, but
        WITHOUT ANY WARRANTY; without even the implied warranty of
        MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU
        Lesser General Public License for more details.

        You should have received a copy of the GNU Lesser General Public License
        along with this program; If not, see <http://www.gnu.org/licenses/>.

COPYRIGHT: (ordered alphabetically)
        Copyright (C) 2017-2023 Red Hat, Inc.
        Copyright (C) 2019-2023 Microsoft Corporation
        Copyright (C) 2022-2023 David Rheinsberg

AUTHORS: (ordered alphabetically)
        Alan Egerton <eggyal@gmail.com>
        Alex James <theracermaster@gmail.com>
        Ayush Singh <ayushsingh1325@gmail.com>
        Boris-Chengbiao Zhou <bobo1239@web.de>
        Bret Barkelew <bret@corthon.com>
        Chris Fernald <chfernal@microsoft.com>
        Christopher Zurcher <christopher.zurcher@microsoft.com>
        David Rheinsberg <david@readahead.eu>
        Dmitry Mostovenko <trueberserker@gmail.com>
        Enric Balletbo i Serra <eballetb@redhat.com>
        Hiroki Tokunaga <tokusan441@gmail.com>
        Joe Richey <joerichey@google.com>
        John Schock <joschock@microsoft.com>
        Kat Perez <katperez@microsoft.com>
        Michael Kubacki <michael.kubacki@microsoft.com>
        Oliver Smith-Denny <osde@microsoft.com>
        Richard Wiedenhöft <richard@wiedenhoeft.xyz>
        Rob Bradford <robert.bradford@intel.com>, <rbradford@rivosinc.com>
        Tom Gundersen <teg@jklm.no>
        Trevor Gross <tmgross@umich.edu>
```

<a id="notice-a0249"></a>
**A0249**

Copyright (c) 2021 Valuable Contributors

<a id="notice-a0250"></a>
**A0250**

```text
# 3rd Party Notices

The `cfg_aliases!` macro uses a lot of the code from [`tectonic_cfg_support::target_cfg!`] macro which is under the following license:

[`tectonic_cfg_support::target_cfg!`]: https://github.com/tectonic-typesetting/tectonic/blob/f2439b936470ad27bdf92882064bc4702ee01899/cfg_support/src/lib.rs#L166

    tectonic_cfg_support is licensed under the MIT License.

    Permission is hereby granted, free of charge, to any person obtaining a copy
    of this software and associated documentation files (the “Software”), to deal
    in the Software without restriction, including without limitation the rights
    to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
    copies of the Software, and to permit persons to whom the Software is
    furnished to do so, subject to the following conditions:

    The above copyright notice and this permission notice shall be included in all
    copies or substantial portions of the Software.

    THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
    IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
    FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
    AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
    LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
    OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
    SOFTWARE.
---
```

<a id="notice-a0251"></a>
**A0251**

```text
Graphosaurus (c) by the petgraph project.

Graphosaurus is licensed under a
Creative Commons Attribution-ShareAlike 4.0 International License.

You should have received a copy of the license along with this
work.  If not, see <http://creativecommons.org/licenses/by-sa/4.0/>.
```

<a id="notice-a0252"></a>
**A0252**

```text
Copyright (c) 2010, Alan Ott, Signal 11 Software
All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:

    * Redistributions of source code must retain the above copyright notice,
      this list of conditions and the following disclaimer.
    * Redistributions in binary form must reproduce the above copyright
      notice, this list of conditions and the following disclaimer in the
      documentation and/or other materials provided with the distribution.
    * Neither the name of Signal 11 Software nor the names of its
      contributors may be used to endorse or promote products derived from
      this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE
ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE
LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR
CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF
SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS
INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN
CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE)
ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE
POSSIBILITY OF SUCH DAMAGE.
```

<a id="notice-a0253"></a>
**A0253**

```text
HIDAPI - Multi-Platform library for
 communication with HID devices.

 Copyright 2009, Alan Ott, Signal 11 Software.
 All Rights Reserved.

 This software may be used by anyone for any reason so
 long as the copyright notice in the source files
 remains intact.
```

<a id="notice-a0254"></a>
**A0254**

```text
HIDAPI can be used under one of three licenses.

1. The GNU General Public License, version 3.0, in LICENSE-gpl3.txt
2. A BSD-Style License, in LICENSE-bsd.txt.
3. The more liberal original HIDAPI license. LICENSE-orig.txt

The license chosen is at the discretion of the user of HIDAPI. For example:
1. An author of GPL software would likely use HIDAPI under the terms of the
GPL.

2. An author of commercial closed-source software would likely use HIDAPI
under the terms of the BSD-style license or the original HIDAPI license.
```

<a id="notice-a0255"></a>
**A0255**

```text
The work in the Hack project is Copyright 2018 Source Foundry Authors and licensed under the MIT License

The work in the DejaVu project was committed to the public domain.

Bitstream Vera Sans Mono Copyright 2003 Bitstream Inc. and licensed under the Bitstream Vera License with Reserved Font Names "Bitstream" and "Vera"
MIT License

Copyright (c) 2018 Source Foundry Authors

Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
BITSTREAM VERA LICENSE

Copyright (c) 2003 by Bitstream, Inc. All Rights Reserved. Bitstream Vera is a trademark of Bitstream, Inc.

Permission is hereby granted, free of charge, to any person obtaining a copy of the fonts accompanying this license ("Fonts") and associated documentation files (the "Font Software"), to reproduce and distribute the Font Software, including without limitation the rights to use, copy, merge, publish, distribute, and/or sell copies of the Font Software, and to permit persons to whom the Font Software is furnished to do so, subject to the following conditions:

The above copyright and trademark notices and this permission notice shall be included in all copies of one or more of the Font Software typefaces.

The Font Software may be modified, altered, or added to, and in particular the designs of glyphs or characters in the Fonts may be modified and additional glyphs or characters may be added to the Fonts, only if the fonts are renamed to names not containing either the words "Bitstream" or the word "Vera".

This License becomes null and void to the extent applicable to Fonts or Font Software that has been modified and is distributed under the "Bitstream Vera" names.

The Font Software may be sold as part of a larger software package but no copy of one or more of the Font Software typefaces may be sold by itself.

THE FONT SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO ANY WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT OF COPYRIGHT, PATENT, TRADEMARK, OR OTHER RIGHT. IN NO EVENT SHALL BITSTREAM OR THE GNOME FOUNDATION BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, INCLUDING ANY GENERAL, SPECIAL, INDIRECT, INCIDENTAL, OR CONSEQUENTIAL DAMAGES, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF THE USE OR INABILITY TO USE THE FONT SOFTWARE OR FROM OTHER DEALINGS IN THE FONT SOFTWARE.

Except as contained in this notice, the names of Gnome, the Gnome Foundation, and Bitstream Inc., shall not be used in advertising or otherwise to promote the sale, use or other dealings in this Font Software without prior written authorization from the Gnome Foundation or Bitstream Inc., respectively. For further information, contact: fonts at gnome dot org.
```

<a id="notice-a0256"></a>
**A0256**

```text
egui-icons.ttf

A subset of emoji-icon-font.ttf (https://github.com/jslegers/emoji-icon-font),
containing only the five glyphs that egui exposes as `egui::special_emojis`:

    U+E618  the Android logo
    U+E61F  the Windows logo
    U+E624  the GitHub logo
    U+E625  the word `git`
    U+F8FF  the Apple logo

No platform font has these, so egui bundles them even when the rest of
emoji-icon-font.ttf is left out (the `monochrome_emoji_fonts` feature).

Regenerate with:

    pip install fonttools
    python3 -m fontTools.subset emoji-icon-font.ttf \
        --unicodes=E618,E61F,E624,E625,F8FF \
        --no-hinting --desubroutinize \
        --output-file=egui-icons.ttf

The license is that of emoji-icon-font.ttf: see emoji-icon-font-mit-license.txt.
```

<a id="notice-a0257"></a>
**A0257**

Copyright (c) 2014 John Slegers

<a id="notice-a0258"></a>
**A0258**

Copyright (c) Microsoft Corporation.

<a id="notice-a0259"></a>
**A0259**

```text
MIT License

    Copyright (c) Microsoft Corporation.

    Permission is hereby granted, free of charge, to any person obtaining a copy
    of this software and associated documentation files (the "Software"), to deal
    in the Software without restriction, including without limitation the rights
    to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
    copies of the Software, and to permit persons to whom the Software is
    furnished to do so, subject to the following conditions:

    The above copyright notice and this permission notice shall be included in all
    copies or substantial portions of the Software.

    THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
    IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
    FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
    AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
    LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
    OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
    SOFTWARE
```

<a id="notice-a0260"></a>
**A0260**

```text
Microsoft UF2

The MIT License (MIT)

Copyright (c) Microsoft Corporation

All rights reserved.
```

<a id="notice-a0261"></a>
**A0261**

```text
Copyright © 2008-2013 Kristian Høgsberg
Copyright © 2010-2013 Intel Corporation
Copyright © 2013      Rafael Antognolli
Copyright © 2013      Jasper St. Pierre
Copyright © 2014      Jonas Ådahl
Copyright © 2014      Jason Ekstrand
Copyright © 2014-2015 Collabora, Ltd.
Copyright © 2015      Red Hat Inc.

Permission is hereby granted, free of charge, to any person obtaining a
copy of this software and associated documentation files (the "Software"),
to deal in the Software without restriction, including without limitation
the rights to use, copy, modify, merge, publish, distribute, sublicense,
and/or sell copies of the Software, and to permit persons to whom the
Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice (including the next
paragraph) shall be included in all copies or substantial portions of the
Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.  IN NO EVENT SHALL
THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
DEALINGS IN THE SOFTWARE.

---

The above is the version of the MIT "Expat" License used by X.org:

    http://cgit.freedesktop.org/xorg/xserver/tree/COPYING
```

<a id="notice-a0262"></a>
**A0262**

Copyright (c) 2014 Mathijs van de Nes

<a id="notice-a0263"></a>
**A0263**

```text
UNICODE, INC. LICENSE AGREEMENT - DATA FILES AND SOFTWARE

Unicode Data Files include all data files under the directories
http://www.unicode.org/Public/, http://www.unicode.org/reports/,
http://www.unicode.org/cldr/data/, http://source.icu-project.org/repos/icu/, and
http://www.unicode.org/utility/trac/browser/.

Unicode Data Files do not include PDF online code charts under the
directory http://www.unicode.org/Public/.

Software includes any source code published in the Unicode Standard
or under the directories
http://www.unicode.org/Public/, http://www.unicode.org/reports/,
http://www.unicode.org/cldr/data/, http://source.icu-project.org/repos/icu/, and
http://www.unicode.org/utility/trac/browser/.

NOTICE TO USER: Carefully read the following legal agreement.
BY DOWNLOADING, INSTALLING, COPYING OR OTHERWISE USING UNICODE INC.'S
DATA FILES ("DATA FILES"), AND/OR SOFTWARE ("SOFTWARE"),
YOU UNEQUIVOCALLY ACCEPT, AND AGREE TO BE BOUND BY, ALL OF THE
TERMS AND CONDITIONS OF THIS AGREEMENT.
IF YOU DO NOT AGREE, DO NOT DOWNLOAD, INSTALL, COPY, DISTRIBUTE OR USE
THE DATA FILES OR SOFTWARE.

COPYRIGHT AND PERMISSION NOTICE

Copyright © 1991-2018 Unicode, Inc. All rights reserved.
Distributed under the Terms of Use in http://www.unicode.org/copyright.html.

Permission is hereby granted, free of charge, to any person obtaining
a copy of the Unicode data files and any associated documentation
(the "Data Files") or Unicode software and any associated documentation
(the "Software") to deal in the Data Files or Software
without restriction, including without limitation the rights to use,
copy, modify, merge, publish, distribute, and/or sell copies of
the Data Files or Software, and to permit persons to whom the Data Files
or Software are furnished to do so, provided that either
(a) this copyright and permission notice appear with all copies
of the Data Files or Software, or
(b) this copyright and permission notice appear in associated
Documentation.

THE DATA FILES AND SOFTWARE ARE PROVIDED "AS IS", WITHOUT WARRANTY OF
ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE
WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
NONINFRINGEMENT OF THIRD PARTY RIGHTS.
IN NO EVENT SHALL THE COPYRIGHT HOLDER OR HOLDERS INCLUDED IN THIS
NOTICE BE LIABLE FOR ANY CLAIM, OR ANY SPECIAL INDIRECT OR CONSEQUENTIAL
DAMAGES, OR ANY DAMAGES WHATSOEVER RESULTING FROM LOSS OF USE,
DATA OR PROFITS, WHETHER IN AN ACTION OF CONTRACT, NEGLIGENCE OR OTHER
TORTIOUS ACTION, ARISING OUT OF OR IN CONNECTION WITH THE USE OR
PERFORMANCE OF THE DATA FILES OR SOFTWARE.

Except as contained in this notice, the name of a copyright holder
shall not be used in advertising or otherwise to promote the sale,
use or other dealings in these Data Files or Software without prior
written authorization of the copyright holder.
```

<a id="notice-a0264"></a>
**A0264**

```text
subsubifd.tif:
  url: https://data.kitware.com/api/v1/file/hashsum/sha512/372ca32735c8a8fdbe2286dabead9e779da63f10ba81eda84625e5273f76d74ca1a47a978f67e9c00c12f7f72009c7b2c07a641e643bb0c463812f4ae7f15d6e/download
  credit: https://github.com/DigitalSlideArchive/tifftools/commit/4d00c70dbce828262f86c1431f7c66b1748965ac
  license: CC0
usda/*.tif
  url: https://registry.opendata.aws/naip/index.html
  credit: NAIP on AWS was accessed on 2026-01-28 from https://registry.opendata.aws/naip.
  license: Public Domain
```

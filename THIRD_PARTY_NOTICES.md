# Third-party notices

This repository distributes source code only. It includes no prebuilt binaries.

gpu-mode-panel itself is MIT-licensed (see [LICENSE](LICENSE)). A release binary statically links Rust crates from
crates.io. Their licenses are permissive; the ones that need a specific notice or a license choice are listed below.
Run `cargo metadata --format-version 1` (or a tool such as `cargo-about` / `cargo-deny`) for the full, current list.

## Fonts embedded by `eframe` (`default_fonts` feature)

`eframe` is built with `default_fonts`, which embeds the font files of the `epaint_default_fonts` crate
(license expression `(MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0`) into the executable:

| Font file | Copyright / origin | License |
|---|---|---|
| `Ubuntu-Light.ttf` | Ubuntu Font Family, Copyright 2010-2011 Canonical Ltd. | Ubuntu Font Licence 1.0 (`UFL.txt`) |
| `NotoEmoji-Regular.ttf` | Noto Emoji, Copyright Google Inc. | SIL Open Font License 1.1 (`OFL.txt`) |
| `Hack-Regular.ttf` | Hack, Copyright 2018 Source Foundry Authors; based on DejaVu (public domain) and Bitstream Vera (Copyright 2003 Bitstream, Inc.) | MIT License + Bitstream Vera License (`Hack-Regular.txt`) |
| `emoji-icon-font.ttf`, `egui-icons.ttf` (subset) | emoji-icon-font, Copyright (c) 2014 John Slegers | MIT License (`emoji-icon-font-mit-license.txt`) |

When redistributing a binary, you must bundle the full OFL-1.1, Ubuntu Font Licence 1.0 and Apache-2.0
license texts and the corresponding copyright notices with the binary. Include the other font licenses
and notices listed above as well. The unmodified fonts' license files are in the `fonts/` directory
of the `epaint_default_fonts` crate.

To ship a binary without these fonts, build `eframe` without `default_fonts` and load your own fonts.

### Fonts loaded at run time (not redistributed)

For Korean text the window loads an installed Windows font at run time (`C:\Windows\Fonts\malgun.ttf`, falling back
to `malgunsl.ttf` / `gulim.ttc`). Those files are read from the user's own Windows installation and are **not**
copied into this repository or into the binary.

## Crates with a license choice

These crates are offered under several licenses. This project uses them under the permissive option shown:

| Crate | Offered as | Used under |
|---|---|---|
| `r-efi` | `MIT OR Apache-2.0 OR LGPL-2.1-or-later` | MIT OR Apache-2.0 (only pulled in for UEFI targets; not part of the Windows build) |
| `self_cell` | `Apache-2.0 OR GPL-2.0-only` | Apache-2.0 |
| `moxcms`, `pxfm` | `BSD-3-Clause OR Apache-2.0` | Apache-2.0 |

## Other permissive licenses in the dependency tree

- **Apache-2.0 only:** `winit`, `glutin`, `glutin_egl_sys`, `glutin_wgl_sys`, `gl_generator`, `khronos_api`,
  `unicode-general-category`; `dpi` is `Apache-2.0 AND MIT`.
- **Zlib:** `foldhash`, `slotmap`, `zlib-rs`. **ISC:** `libloading`.
- Everything else is MIT and/or Apache-2.0 (some also Zlib, BSD-2/3-Clause, Unlicense, 0BSD or Unicode-3.0).

Apache-2.0 requires that redistributions keep any `NOTICE` file a crate provides; none of the crates above ships one
at the versions in `Cargo.lock` at the time of writing — re-check when you update dependencies.

## Trademarks

ComfyUI, Ollama, Forge, OpenVINO, NVIDIA, Windows and other product names are trademarks of their respective owners.
This project is not affiliated with any of them.

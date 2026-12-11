# Tray icon assets

`tray-phone.svg` is the editable source: the Miuix `PhoneBackupRestore` variable
symbol (regular weight) from
[compose-miuix-ui/miuix](https://github.com/compose-miuix-ui/miuix)
(Apache-2.0), rendered line-only with a transparent interior.

StatusNotifierItem only carries raw ARGB32 pixmaps (no SVG), so `tray-22.png`
through `tray-128.png` are the same SVG rasterized at each exact panel size.
Rendering per size avoids downscaling blur; `src/tray.rs` only decodes and
converts them to ARGB32.

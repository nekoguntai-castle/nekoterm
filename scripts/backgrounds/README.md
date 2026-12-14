# Background pack pictures

The pictures in `assets/backgrounds/` are rendered by these scripts, from code only. Aurora,
Lagoon, Ember and Dawn (`genbg.ps1`, `ribbons.ps1`): soft colour blobs mixed over a dark (or, for
Dawn, light) base, a little grain against banding, then a band of thin line "ribbons". The others
(the Sakura set, Dunes, Contours, Graphite, Bokeh, Low-poly, Flow, Marble, Prism, Borealis) are
drawn by `Gen.cs` with fixed seeds; it also holds a few designs that are not in the pack. No photo or third-party image
goes in, so they are under the repository's licence.

They are not part of the app: each release publishes them as optional downloads (see `docs/windows-arm64.md`, release assets), which Settings > Background offers. They are 5120x2880 JPEGs (quality 90, 1 to 3.6 MB each, 30 MB in all) so that Fill covers 4K, 5K, 16:10 and
ultrawide screens without upscaling.

Rebuild them on Windows with Windows PowerShell 5.1 (`System.Drawing`):

    powershell -ExecutionPolicy Bypass -File scripts\backgrounds\make.ps1

The output is deterministic for a given .NET version (fixed seeds), but JPEG encoders differ, so
expect byte differences between machines.

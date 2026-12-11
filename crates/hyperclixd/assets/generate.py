#!/usr/bin/env python3
"""Regenerate the four tray icon variants from tray-phone.svg.

Each variant is rasterized at the exact StatusNotifierItem pixmap sizes so the
daemon never has to scale icons at runtime. Requires `rsvg-convert`.
"""
from pathlib import Path
import subprocess

ASSETS = Path(__file__).resolve().parent
SIZES = (22, 24, 32, 48, 64, 128)
BASE = (ASSETS / "tray-phone.svg").read_text()
PLACEHOLDER = "__TRAY_LINE_COLOR__"
if 'fill="#1E232B"' not in BASE:
    raise SystemExit("tray-phone.svg no longer contains the expected base fill")
BASE = BASE.replace('fill="#1E232B"', f'fill="{PLACEHOLDER}"')

# Light panel -> dark glyph; dark panel -> light glyph.
LINE_COLORS = {"light": "#1E232B", "dark": "#E8EAED"}
# Connected gets an emerald dot; disconnected a neutral slate dot.
DOT_COLORS = {"connected": "#2ECC71", "disconnected": "#9CA3AF"}
DOT_X, DOT_Y = 1010, 1075
DOT_RING_R, DOT_CORE_R = 190, 140


def variant(theme: str, state: str) -> str:
    line = LINE_COLORS[theme]
    svg = BASE.replace(PLACEHOLDER, line)
    dot = (
        f'<circle cx="{DOT_X}" cy="{DOT_Y}" r="{DOT_RING_R}" fill="{line}"/>'
        f'<circle cx="{DOT_X}" cy="{DOT_Y}" r="{DOT_CORE_R}" fill="{DOT_COLORS[state]}"/>'
    )
    return svg.replace("</svg>", f"{dot}</svg>")


def main() -> None:
    for theme in LINE_COLORS:
        for state in DOT_COLORS:
            name = f"tray-{theme}-{state}"
            svg = ASSETS / f"{name}.svg"
            svg.write_text(variant(theme, state))
            for size in SIZES:
                png = ASSETS / f"{name}-{size}.png"
                subprocess.run(
                    ["rsvg-convert", "-w", str(size), "-h", str(size), "-o", str(png), str(svg)],
                    check=True,
                )
            print(f"generated {name}.svg + {len(SIZES)} PNGs")


if __name__ == "__main__":
    main()

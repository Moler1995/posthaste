#!/usr/bin/env python3
"""Build the bundled interface face from the upstream Noto Sans SC variable font.

The application ships `Posthaste Sans SC` at 400 and 600. This script instances
the upstream variable font at those weights, subsets it to the characters the
interface can draw, redraws the ellipsis on the baseline, renames the family,
and writes the two binaries plus the upstream licence next to them.

Upstream: Noto Sans SC, SIL Open Font License 1.1.
Source:   https://github.com/google/fonts/tree/main/ofl/notosanssc

The binaries are checked in; the build never runs this script.

Usage:
    python -m venv .venv
    .venv/Scripts/python -m pip install fonttools
    .venv/Scripts/python tools/fonts/make-fonts.py \
        --source path/to/NotoSansSC[wght].ttf \
        --ofl path/to/OFL.txt \
        --out resources/fonts
"""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

from fontTools import subset
from fontTools.pens.transformPen import TransformPen
from fontTools.pens.ttGlyphPen import TTGlyphPen
from fontTools.ttLib import TTFont
from fontTools.varLib import instancer

FAMILY = "Posthaste Sans SC"
WEIGHTS = (
    # (wght value, name-table subfamily, PostScript name, file name)
    (400, "Regular", "PosthasteSansSC-Regular", "PosthasteSansSC-Regular.ttf"),
    (600, "SemiBold", "PosthasteSansSC-SemiBold", "PosthasteSansSC-SemiBold.ttf"),
)

# Code points every weight keeps, beyond the GB2312 Han characters. Latin-1 and
# the punctuation/symbol blocks the interface and user data can draw.
EXTRA_RANGES = (
    (0x0020, 0x007E),  # basic Latin
    (0x00A0, 0x00FF),  # Latin-1 supplement
    (0x0100, 0x017F),  # Latin extended-A
    (0x0180, 0x024F),  # Latin extended-B
    (0x0300, 0x036F),  # combining diacritical marks
    (0x2000, 0x206F),  # general punctuation
    (0x20A0, 0x20BF),  # currency symbols
    (0x2100, 0x214F),  # letterlike symbols
    (0x2190, 0x21FF),  # arrows
    (0x2200, 0x22FF),  # mathematical operators
    (0x2500, 0x257F),  # box drawing
    (0x25A0, 0x25FF),  # geometric shapes
    (0x2600, 0x26FF),  # miscellaneous symbols
    (0x3000, 0x303F),  # CJK symbols and punctuation
    (0xFE10, 0xFE1F),  # vertical forms
    (0xFE30, 0xFE4F),  # CJK compatibility forms
    (0xFF00, 0xFFEF),  # halfwidth and fullwidth forms
)


def gb2312_characters() -> set[str]:
    """Every character GB2312 encodes: ASCII, symbols, and the 6763 Han glyphs."""
    characters: set[str] = set()
    for lead in range(0xA1, 0xF8):
        for trail in range(0xA1, 0xFF):
            try:
                characters.add(bytes((lead, trail)).decode("gb2312"))
            except UnicodeDecodeError:
                continue
    return characters


def requested_code_points() -> set[int]:
    code_points = set(gb2312_characters())
    for start, end in EXTRA_RANGES:
        code_points.update(chr(code_point) for code_point in range(start, end + 1))
    return {ord(character) for character in code_points}


def baseline_ellipsis(font: TTFont) -> None:
    """Redraw U+2026 as three periods on the baseline.

    The upstream face centers its ellipsis in the em box, which is the Chinese
    convention and reads as a raised mark after Latin text in interface labels.
    The glyph is rebuilt from three copies of the face's own period and takes
    their combined advance, so it lays out exactly like `...` in that weight.
    """
    cmap = font.getBestCmap()
    ellipsis = cmap.get(0x2026)
    period = cmap.get(0x002E)
    if ellipsis is None or period is None or ellipsis == period:
        return
    step, _ = font["hmtx"][period]
    glyph_set = font.getGlyphSet()
    pen = TTGlyphPen(glyph_set)
    for index in range(3):
        glyph_set[period].draw(TransformPen(pen, (1, 0, 0, 1, step * index, 0)))
    glyph = pen.glyph()
    glyph.recalcBounds(font["glyf"])
    font["glyf"][ellipsis] = glyph
    font["hmtx"][ellipsis] = (step * 3, glyph.xMin)


def rename(font: TTFont, weight: int, subfamily: str, postscript: str) -> None:
    names = font["name"]
    values = {
        1: FAMILY,
        2: subfamily,
        4: f"{FAMILY} {subfamily}",
        6: postscript,
        16: FAMILY,
        17: subfamily,
    }
    for name_id, value in values.items():
        for platform_id, encoding_id, language_id in (
            (3, 1, 0x409),  # Windows, Unicode BMP, US English
            (1, 0, 0),  # Macintosh, Roman, English
        ):
            names.setName(value, name_id, platform_id, encoding_id, language_id)

    os2 = font["OS/2"]
    os2.usWeightClass = weight
    # Bit 5 (bold) is for weights the platform would embolden; keep it clear so
    # DirectWrite selects the real 600 face instead of synthesizing one.
    os2.fsSelection &= ~(1 << 5)
    font["head"].macStyle = 1 if weight >= 700 else 0


def build_weight(source: Path, weight: int, subfamily: str, postscript: str, out: Path) -> Path:
    variable = TTFont(source)
    instance = instancer.instantiateVariableFont(variable, {"wght": weight}, inplace=False)
    rename(instance, weight, subfamily, postscript)

    options = subset.Options()
    options.layout_features = ["*"]
    options.name_IDs = ["*"]
    options.name_legacy = True
    options.name_languages = ["*"]
    options.notdef_outline = True
    options.recalc_bounds = True
    options.drop_tables += ["DSIG"]

    subsetter = subset.Subsetter(options)
    subsetter.populate(unicodes=requested_code_points())
    subsetter.subset(instance)
    baseline_ellipsis(instance)

    target = out / f"{postscript}.ttf"
    instance.save(target)
    return target


def describe(path: Path) -> None:
    font = TTFont(path)
    names = font["name"]
    size = path.stat().st_size
    weight = font["OS/2"].usWeightClass
    print(f"{path.name}: {size / 1024 / 1024:.2f} MiB, weight {weight}, "
          f"family {names.getDebugName(16)!r}, glyphs {len(font.getBestCmap())}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", required=True, type=Path, help="NotoSansSC[wght].ttf")
    parser.add_argument("--ofl", required=True, type=Path, help="upstream OFL.txt")
    parser.add_argument("--out", required=True, type=Path, help="resources/fonts")
    args = parser.parse_args()

    if not args.source.is_file():
        parser.error(f"source font not found: {args.source}")
    if not args.ofl.is_file():
        parser.error(f"licence not found: {args.ofl}")

    args.out.mkdir(parents=True, exist_ok=True)
    for weight, subfamily, postscript, _ in WEIGHTS:
        target = build_weight(args.source, weight, subfamily, postscript, args.out)
        describe(target)

    (args.out / "OFL.txt").write_bytes(args.ofl.read_bytes())
    return 0


if __name__ == "__main__":
    sys.exit(main())

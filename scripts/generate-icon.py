"""Pack the application icon and the sidebar brand mark from the brand assets.

The artwork is **C3 / THE WAX** from ``resources/brand/brand-mark/``. It is
hand-written SVG rendered to a PNG outside this repository; this script does
not draw it. Both seals are transparent renders of the seal group alone,
without the badge background or wordmark, so every icon slot shows the wax on
whatever surface it lands on. The script packs the Windows icon container:

- ``resources/icons/posthaste.ico`` with 16, 24, 32, 48, 64, 128, and 256 px
  frames, embedded in the executable by ``build.rs``.
- ``resources/icons/posthaste-mark.png``, the seal at 36x36, drawn at 18
  logical pixels in the sidebar's brand row. gpui cannot decode ICO, so the
  mark needs its own raster file.

Frames below ``DETAIL_FLOOR`` come from ``seal-small.png``, the character-only
cut: it drops the ring inscription, and the hare of the detailed seal is scaled
up to fill the face. The 26-unit ring text turns into dark specks below 128 px,
while the single dark hare still reads at 24 px. The 128 and 256 px frames come
from the detailed ``seal.png``, where the engraving is readable. Every frame is
a LANCZOS reduction of the 1024 px transparent seal, so the silhouette matches
at every size. The icon deliberately uses C3 below its usual 128 px floor: as
application chrome it needs one mark that survives the small slots.

The small sizes take a shared treatment: the rim silhouette is rebuilt from a
blurred, thresholded alpha so notches and detached droplets cannot collapse
into dark specks at 18 px, and the hare is enlarged about 12% and darkened so
the face keeps one clear device. The chain and its parameters are the A2 cut
accepted in the brand-mark size study (``design/brand-mark-size-demo`` in the
private specs repository). Only the silhouette is rebuilt; the face's
shading, grain, and wax red keep the shipped render's values.

The treated cut feeds the in-app mark and every ICO frame below 128 px. All
frames, the detailed 128 and 256 px ones included, are then enlarged about 8%
about the seal's visible centre so the wax fills more of the icon cell and
the taskbar icon reads at the same weight as its neighbours; the contact
shadow runs off the frame edge, as it already does at the canvas bottom.

This script is a maintenance tool, not a build prerequisite. Pillow is not
required to build Posthaste; the committed ICO and PNG are used as-is.
Regenerate only when the brand asset changes.

Requirements:
    Python 3.10+ and Pillow (``pip install pillow``).

Usage:
    python scripts/generate-icon.py [--out resources/icons/posthaste.ico]
                                    [--mark-out resources/icons/posthaste-mark.png]
"""

from __future__ import annotations

import argparse
import io
import struct
from pathlib import Path
from typing import cast

from PIL import Image, ImageChops, ImageDraw, ImageFilter

ROOT = Path(__file__).resolve().parent.parent
BRAND = ROOT / "resources" / "brand" / "brand-mark"
DETAILED_SEAL = BRAND / "seal.png"
SMALL_SEAL = BRAND / "seal-small.png"

EXPECTED_SIZES = (16, 24, 32, 48, 64, 128, 256)
# Frames at or above this size show the ring inscription; smaller ones use the
# character-only cut.
DETAIL_FLOOR = 128

# Small-size treatment for the in-app mark, applied at MARK_SOURCE px. The
# parameters are the A2 cut from the brand-mark size study; see the module
# docstring. The mark itself is MARK_SIZE, twice its 18 logical px draw size.
MARK_SIZE = 36
MARK_SOURCE = 256
RIM_BLUR = 10  # Gaussian radius, px at MARK_SOURCE
RIM_THRESHOLD = 110  # alpha at or above this is inside the silhouette
RIM_FEATHER = 0.8  # px, softens the rebuilt silhouette edge
HARE_THRESHOLD = 78  # luminance below this is the hare
HARE_RADIUS = 0.36  # fraction of the width searched around the centre
HARE_BLUR = 1.2  # px, smooths the hare mask before it is scaled
HARE_SCALE = 1.12  # the hare grows this much about its centre
HARE_DARKEN = 0.82  # the hare keeps this fraction of its median tone
# Every ICO frame's content is enlarged this much about the seal's visible
# centre, so the wax fills more of the icon cell.
ICO_SCALE = 1.08


def source_for(size: int) -> Path:
    return DETAILED_SEAL if size >= DETAIL_FLOOR else SMALL_SEAL


def load_seal(path: Path) -> Image.Image:
    with Image.open(path) as source:
        image = source.convert("RGBA")
    if image.size != (1024, 1024):
        raise SystemExit(f"{path.name}: expected 1024x1024, found {image.size}")
    return image


def fill_frame(seal: Image.Image, size: int, scale: float = ICO_SCALE) -> Image.Image:
    """Reduce ``seal`` to a frame with its content enlarged by ``scale``.

    The seal is scaled about its visible centre and cropped back to a square
    before the LANCZOS reduction, so the wax fills more of the icon cell.
    """
    alpha = seal.getchannel("A")
    box = alpha.point([255 if value >= 8 else 0 for value in range(256)]).getbbox()
    if box is None:
        raise SystemExit(f"{size} px frame has no visible seal")
    centre_x = (box[0] + box[2]) / 2
    centre_y = (box[1] + box[3]) / 2
    big = seal.resize(
        (round(seal.width * scale), round(seal.height * scale)),
        Image.Resampling.LANCZOS,
    )
    left = round(centre_x * scale - seal.width / 2)
    top = round(centre_y * scale - seal.height / 2)
    cropped = big.crop((left, top, left + seal.width, top + seal.height))
    return cropped.resize((size, size), Image.Resampling.LANCZOS)


def masked_median(image: Image.Image, mask: Image.Image) -> tuple[float, float, float]:
    """Return the per-channel median of ``image`` over ``mask``'s set pixels.

    Pillow's ``histogram()`` counts the whole image, so the RGB image is pasted
    onto black through the mask and the masked-out pixels are subtracted from
    bin 0. Even counts take the lower middle value; the half-step difference
    from numpy's average of the middle two cannot show at 40 px.
    """
    rgb = image.convert("RGB")
    set_pixels = mask.histogram()[255]
    if set_pixels == 0:
        raise SystemExit("hare mask is empty")
    painted = Image.new("RGB", rgb.size)
    painted.paste(rgb, mask=mask)
    bins = painted.histogram()
    unhit = rgb.width * rgb.height - set_pixels
    medians: list[float] = []
    for channel in range(3):
        counts = bins[channel * 256 : (channel + 1) * 256]
        counts[0] -= unhit
        total = 0
        for value, count in enumerate(counts):
            total += count
            if total * 2 >= set_pixels:
                medians.append(float(value))
                break
    return cast(tuple[float, float, float], tuple(medians))


def clean_rim(
    src: Image.Image,
    radius: float = RIM_BLUR,
    threshold: int = RIM_THRESHOLD,
    feather: float = RIM_FEATHER,
) -> Image.Image:
    """Replace the alpha channel with a blurred, thresholded silhouette.

    The twelve gentle humps of the wax survive; the deep notches and detached
    droplets that collapse into dark specks at the drawn size do not. RGB is
    untouched, so the face shading, grain, and wax red keep their values.
    """
    mask = (
        src.getchannel("A")
        .filter(ImageFilter.GaussianBlur(radius))
        .point([255 if value >= threshold else 0 for value in range(256)])
    )
    out = src.copy()
    out.putalpha(mask.filter(ImageFilter.GaussianBlur(feather)))
    return out


def enlarge_hare(
    img: Image.Image,
    threshold: int = HARE_THRESHOLD,
    radius: float = HARE_RADIUS,
    feather: float = HARE_BLUR,
    scale: float = HARE_SCALE,
    darken: float = HARE_DARKEN,
) -> Image.Image:
    """Scale the hare mask up about its centre and darken what it covers.

    The mask is every pixel darker than ``threshold`` inside ``radius`` of the
    centre, so the rim shadow is not mistaken for the device. The enlarged hare
    is flattened to its darkened median tone, as the reference cut does, so it
    stays one readable shape at the drawn size.
    """
    width, height = img.size
    circle = Image.new("L", img.size, 0)
    ImageDraw.Draw(circle).ellipse(
        (
            width * (0.5 - radius),
            height * (0.5 - radius),
            width * (0.5 + radius),
            height * (0.5 + radius),
        ),
        fill=255,
    )
    hare = ImageChops.multiply(
        img.convert("L").point([255 if value < threshold else 0 for value in range(256)]),
        circle,
    )
    mask = hare.filter(ImageFilter.GaussianBlur(feather))
    box = mask.getbbox() or (0, 0, width, height)
    grown = mask.crop(box).resize(
        (
            int((box[2] - box[0]) * scale),
            int((box[3] - box[1]) * scale),
        ),
        Image.Resampling.LANCZOS,
    )
    bigger = Image.new("L", img.size, 0)
    bigger.paste(
        grown,
        (
            int((box[0] + box[2]) / 2 - grown.width / 2),
            int((box[1] + box[3]) / 2 - grown.height / 2),
        ),
    )
    fill = tuple(int(channel * darken) for channel in masked_median(img, hare))
    layer = Image.new("RGBA", img.size, fill + (0,))
    layer.putalpha(bigger)
    out = img.convert("RGBA").copy()
    out.alpha_composite(layer)
    return out


def small_size_mark(seal: Image.Image) -> Image.Image:
    """Return the treated cut the in-app mark is reduced from."""
    cut = seal.resize((MARK_SOURCE, MARK_SOURCE), Image.Resampling.LANCZOS)
    return enlarge_hare(clean_rim(cut))


def bmp_frame(image: Image.Image) -> bytes:
    """Encode a 32-bit BGRA icon frame with the required empty AND mask."""
    width, height = image.size
    pixels = image.load()
    assert pixels is not None
    rows = bytearray()
    for y in range(height - 1, -1, -1):
        for x in range(width):
            red, green, blue, alpha = pixels[x, y]
            rows += bytes((blue, green, red, alpha))
    and_stride = ((width + 31) // 32) * 4
    and_mask = b"\x00" * (and_stride * height)
    header = struct.pack(
        "<IiiHHIIiiII",
        40,  # biSize
        width,
        height * 2,  # XOR bitmap plus AND mask
        1,  # biPlanes
        32,  # biBitCount
        0,  # biCompression (BI_RGB)
        len(rows) + len(and_mask),
        0,
        0,
        0,
        0,
    )
    return header + bytes(rows) + and_mask


def png_frame(image: Image.Image) -> bytes:
    buffer = io.BytesIO()
    image.save(buffer, format="PNG", optimize=True)
    return buffer.getvalue()


def write_ico(path: Path, frames: list[tuple[int, bytes]]) -> None:
    directory = struct.pack("<HHH", 0, 1, len(frames))
    offset = 6 + 16 * len(frames)
    entries = bytearray()
    payload = bytearray()
    for size, data in frames:
        dimension = 0 if size >= 256 else size
        entries += struct.pack(
            "<BBBBHHII",
            dimension,
            dimension,
            0,  # color count
            0,  # reserved
            1,  # planes
            32,  # bit count
            len(data),
            offset,
        )
        payload += data
        offset += len(data)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(directory + bytes(entries) + bytes(payload))


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--out",
        type=Path,
        default=ROOT / "resources" / "icons" / "posthaste.ico",
        help="output ICO path (default: resources/icons/posthaste.ico)",
    )
    parser.add_argument(
        "--mark-out",
        type=Path,
        default=ROOT / "resources" / "icons" / "posthaste-mark.png",
        help="output in-app mark path (default: resources/icons/posthaste-mark.png)",
    )
    args = parser.parse_args()

    seals = {DETAILED_SEAL: load_seal(DETAILED_SEAL), SMALL_SEAL: load_seal(SMALL_SEAL)}
    # The small frames are reduced from the treated cut; the detailed seal
    # keeps its ring inscription at 128 px and above.
    cuts = {
        SMALL_SEAL: small_size_mark(seals[SMALL_SEAL]),
        DETAILED_SEAL: seals[DETAILED_SEAL],
    }
    images: dict[int, Image.Image] = {}
    sources: dict[int, Path] = {}
    for size in EXPECTED_SIZES:
        source = source_for(size)
        if source not in cuts:
            raise SystemExit(f"{size} px frame has no source seal: {source}")
        images[size] = fill_frame(cuts[source], size)
        sources[size] = source
    # The floor is the whole point of the split: frames below it must come from
    # the character-only cut, and the large frames from the detailed seal.
    for size in EXPECTED_SIZES:
        expected = SMALL_SEAL if size < DETAIL_FLOOR else DETAILED_SEAL
        if sources[size] != expected:
            raise SystemExit(f"{size} px frame packed from {sources[size].name}")

    # The wax is the icon, so the smallest frame must still show a red centre
    # rather than collapsing into the dark badge background.
    red, green, blue, alpha = cast(
        tuple[int, int, int, int], images[16].getpixel((8, 8))
    )
    if alpha < 200 or red <= green or red <= blue:
        raise SystemExit("16 px frame does not show the wax seal")

    frames: list[tuple[int, bytes]] = []
    for size in EXPECTED_SIZES:
        image = images[size]
        frames.append((size, png_frame(image) if size >= 256 else bmp_frame(image)))

    write_ico(args.out, frames)

    # Read the directory back so a malformed file fails here, not in Explorer.
    data = args.out.read_bytes()
    reserved, kind, count = struct.unpack_from("<HHH", data)
    found = []
    for index in range(count):
        width, height = struct.unpack_from("<BB", data, 6 + 16 * index)
        found.append((width or 256, height or 256))
    if (reserved, kind) != (0, 1):
        raise SystemExit("ICO header is malformed")
    if tuple(size for size, _ in found) != EXPECTED_SIZES:
        raise SystemExit(f"ICO frames are wrong: {found}")

    print(f"wrote {args.out} ({args.out.stat().st_size} bytes)")
    print(
        "frames: "
        + ", ".join(f"{size} px <- {sources[size].name}" for size in EXPECTED_SIZES)
    )

    # The in-app mark is the treated cut reduced to twice its 18 logical px
    # draw size; it does not take the icon's content scale, because the brand
    # row already sets its size to fit the caption.
    mark = cuts[SMALL_SEAL].resize((MARK_SIZE, MARK_SIZE), Image.Resampling.LANCZOS)
    args.mark_out.parent.mkdir(parents=True, exist_ok=True)
    mark.save(args.mark_out, format="PNG", optimize=True)
    with Image.open(args.mark_out) as saved:
        if saved.size != (MARK_SIZE, MARK_SIZE) or saved.mode != "RGBA":
            raise SystemExit(f"mark is malformed: {saved.size} {saved.mode}")
    print(f"wrote {args.mark_out} ({args.mark_out.stat().st_size} bytes)")


if __name__ == "__main__":
    main()

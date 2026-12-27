#!/usr/bin/env python3
"""Build ``temp/DORO.BIN`` (and a contact-sheet preview) from the classic Doro.

Pack format (little-endian, see ``.omc/handoffs/team-doro-clock-spec.md``):

- Header 16 B: magic ``DORO``, u16 version=1, u16 clip_count=3,
  u32 total_len, u32 reserved=0.
- 3 clip entries x 20 B: u8 kind, u8 reserved, u16 frame_ms, u16 width,
  u16 height, u16 frames, u16 reserved, u32 data_offset, u32 data_len.
- Header+table = 76 B, followed by contiguous RGBA8888 pixel data
  (bytes R,G,B,A, row-major from top-left) for each clip.

Clips derived deterministically from ``assets/doro/doro-classic.png``
(transparent background, alpha preserved):

- kind 0 ``small_idle``  96x96,   4 frames @ 420 ms (subtle bob/breath)
- kind 1 ``focus_idle``  192x180, 4 frames @ 420 ms (subtle bob/breath)
- kind 2 ``focus_poke``  192x180, 5 frames @ 90 ms
  (squash -> jump -> peak -> land -> settle)

Stdlib + Pillow only. No timestamps/randomness: same input, same bytes.
"""

from __future__ import annotations

import argparse
import struct
import sys
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

REPO_ROOT = Path(__file__).resolve().parents[2]
DEFAULT_SOURCE = REPO_ROOT / "assets" / "doro" / "doro-classic.png"
DEFAULT_OUT = REPO_ROOT / "temp" / "DORO.BIN"
DEFAULT_PREVIEW = REPO_ROOT / "temp" / "doro-contact.png"

HEADER_SIZE = 76
EXPECTED_TOTAL_LEN = 1_391_692
MIN_EDGE_MARGIN = 4  # px; every frame's content stays this far from canvas edges

HEADER = struct.Struct("<4sHHII")
CLIP_ENTRY = struct.Struct("<BBHHHHHII")
assert HEADER.size == 16 and CLIP_ENTRY.size == 20

# (kind, name, width, height, frames, frame_ms)
CLIP_DEFS = (
    (0, "small_idle", 96, 96, 4, 420),
    (1, "focus_idle", 192, 180, 4, 420),
    (2, "focus_poke", 192, 180, 5, 90),
)

# Idle: (sx_mult, sy_mult, dy_px, anchor) -- a gentle breath/bob loop.
IDLE_PARAMS = (
    (1.000, 1.000, 0, "bottom"),
    (1.012, 0.990, 1, "bottom"),
    (1.000, 1.010, -2, "bottom"),
    (0.994, 1.000, -1, "bottom"),
)

# Poke: squash -> liftoff stretch -> peak -> land squash -> settle.
POKE_PARAMS = (
    (1.08, 0.84, 0, "bottom"),    # squash
    (0.92, 1.06, -6, "center"),   # jump (stretch, leaving ground)
    (0.98, 1.00, -12, "center"),  # peak (highest point)
    (1.06, 0.88, 0, "bottom"),    # land (squash on touchdown)
    (1.03, 0.98, -2, "center"),   # settle (near-neutral rebound)
)

# Outer margins (px) left around the base fit inside each canvas.
SMALL_MARGIN = 6
FOCUS_MARGIN = 8
# Poke renders the base fit slightly smaller so squash/jump extremes keep
# their edge margins; squash/land frames are bottom-anchored on the same
# ground line as focus_idle's neighbours in the poke clip.
POKE_BASE_SCALE = 0.94


def premultiply(img: Image.Image) -> Image.Image:
    """RGBA -> RGBA with RGB scaled by A/255 (avoids transparent-RGB bleed)."""
    data = img.tobytes()
    out = bytearray(len(data))
    for i in range(0, len(data), 4):
        a = data[i + 3]
        if a == 0:
            continue
        if a == 255:
            out[i : i + 4] = data[i : i + 4]
        else:
            out[i] = data[i] * a // 255
            out[i + 1] = data[i + 1] * a // 255
            out[i + 2] = data[i + 2] * a // 255
            out[i + 3] = a
    result = Image.new("RGBA", img.size)
    result.frombytes(bytes(out))
    return result


def unpremultiply(img: Image.Image) -> Image.Image:
    """Inverse of :func:`premultiply`."""
    data = img.tobytes()
    out = bytearray(len(data))
    for i in range(0, len(data), 4):
        a = data[i + 3]
        if a == 0:
            continue
        if a == 255:
            out[i : i + 4] = data[i : i + 4]
        else:
            half = a // 2
            out[i] = min(255, (data[i] * 255 + half) // a)
            out[i + 1] = min(255, (data[i + 1] * 255 + half) // a)
            out[i + 2] = min(255, (data[i + 2] * 255 + half) // a)
            out[i + 3] = a
    result = Image.new("RGBA", img.size)
    result.frombytes(bytes(out))
    return result


class FrameRenderer:
    """Renders transformed copies of the cropped source onto clip canvases."""

    def __init__(self, source: Image.Image) -> None:
        alpha_bbox = source.split()[3].getbbox()
        if alpha_bbox is None:
            raise ValueError("source image has no opaque pixels")
        self.source = premultiply(source.crop(alpha_bbox))
        self._resized: dict[tuple[int, int], Image.Image] = {}

    def _sprite(self, width: int, height: int) -> Image.Image:
        key = (width, height)
        sprite = self._resized.get(key)
        if sprite is None:
            resized = self.source.resize(key, Image.LANCZOS)
            sprite = unpremultiply(resized)
            self._resized[key] = sprite
        return sprite

    @staticmethod
    def _fit(source_w: int, source_h: int, avail_w: int, avail_h: int) -> tuple[int, int]:
        scale = min(avail_w / source_w, avail_h / source_h)
        w = max(1, min(avail_w, round(source_w * scale)))
        h = max(1, min(avail_h, round(source_h * scale)))
        return w, h

    def frame(
        self,
        canvas_w: int,
        canvas_h: int,
        margin: int,
        base_scale: float,
        sx_mult: float,
        sy_mult: float,
        dy: int,
        anchor: str,
    ) -> Image.Image:
        src_w, src_h = self.source.size
        base_w, base_h = self._fit(
            src_w, src_h, canvas_w - 2 * margin, canvas_h - 2 * margin
        )
        w = max(1, round(base_w * base_scale * sx_mult))
        h = max(1, round(base_h * base_scale * sy_mult))
        x = (canvas_w - w) // 2
        base_top = (canvas_h - round(base_h * base_scale)) // 2
        if anchor == "bottom":
            y = base_top + round(base_h * base_scale) - h + dy
        elif anchor == "center":
            y = (canvas_h - h) // 2 + dy
        else:
            raise ValueError(f"unknown anchor {anchor!r}")
        if (
            x < MIN_EDGE_MARGIN
            or y < MIN_EDGE_MARGIN
            or x + w > canvas_w - MIN_EDGE_MARGIN
            or y + h > canvas_h - MIN_EDGE_MARGIN
        ):
            raise ValueError(
                f"frame {w}x{h} at ({x},{y}) breaks {MIN_EDGE_MARGIN}px margin "
                f"inside {canvas_w}x{canvas_h} canvas"
            )
        canvas = Image.new("RGBA", (canvas_w, canvas_h), (0, 0, 0, 0))
        sprite = self._sprite(w, h)
        canvas.paste(sprite, (x, y), sprite)
        return canvas


def build_frames(renderer: FrameRenderer) -> dict[int, list[Image.Image]]:
    frames: dict[int, list[Image.Image]] = {}
    for kind, _name, width, height, count, _ms in CLIP_DEFS:
        if kind == 0:
            clips = [
                renderer.frame(width, height, SMALL_MARGIN, 1.0, *p)
                for p in IDLE_PARAMS
            ]
        elif kind == 1:
            clips = [
                renderer.frame(width, height, FOCUS_MARGIN, 1.0, *p)
                for p in IDLE_PARAMS
            ]
        else:
            clips = [
                renderer.frame(width, height, FOCUS_MARGIN, POKE_BASE_SCALE, *p)
                for p in POKE_PARAMS
            ]
        if len(clips) != count:
            raise AssertionError(f"clip {kind}: built {len(clips)} frames, want {count}")
        frames[kind] = clips
    return frames


def pack(frames: dict[int, list[Image.Image]]) -> bytes:
    entries = []
    data = bytearray()
    offset = HEADER_SIZE
    for kind, _name, width, height, count, frame_ms in CLIP_DEFS:
        clip_frames = frames[kind]
        payload = b"".join(img.tobytes() for img in clip_frames)
        expected = width * height * 4 * count
        if len(payload) != expected:
            raise AssertionError(f"clip {kind}: payload {len(payload)} != {expected}")
        entries.append(
            CLIP_ENTRY.pack(kind, 0, frame_ms, width, height, count, 0, offset, len(payload))
        )
        data += payload
        offset += len(payload)
    total_len = offset
    if total_len != EXPECTED_TOTAL_LEN:
        raise AssertionError(f"total_len {total_len} != expected {EXPECTED_TOTAL_LEN}")
    header = HEADER.pack(b"DORO", 1, len(CLIP_DEFS), total_len, 0)
    blob = header + b"".join(entries) + bytes(data)
    if len(blob) != total_len:
        raise AssertionError(f"packed {len(blob)} bytes, header says {total_len}")
    verify(blob)
    return blob


def verify(blob: bytes) -> list[tuple[int, int, int, int, int, int, int]]:
    """Parse the pack back and validate structure; returns clip entry tuples."""
    magic, version, clip_count, total_len, reserved = HEADER.unpack_from(blob, 0)
    if magic != b"DORO" or version != 1 or clip_count != 3 or reserved != 0:
        raise ValueError(f"bad header: magic={magic!r} version={version} clips={clip_count}")
    if total_len != EXPECTED_TOTAL_LEN or len(blob) != total_len:
        raise ValueError(f"bad total_len {total_len} (blob {len(blob)} bytes)")
    entries = []
    offset = HEADER_SIZE
    for i in range(clip_count):
        entry = CLIP_ENTRY.unpack_from(blob, HEADER.size + i * CLIP_ENTRY.size)
        kind, _r1, frame_ms, w, h, frames, _r2, data_offset, data_len = entry
        if kind != CLIP_DEFS[i][0]:
            raise ValueError(f"clip {i}: kind {kind}, want {CLIP_DEFS[i][0]}")
        if (w, h, frames, frame_ms) != CLIP_DEFS[i][2:6]:
            raise ValueError(f"clip {kind}: unexpected dims/frames/frame_ms {entry}")
        if data_offset != offset:
            raise ValueError(f"clip {kind}: offset {data_offset}, want contiguous {offset}")
        if data_len != w * h * 4 * frames:
            raise ValueError(f"clip {kind}: data_len {data_len} != w*h*4*frames")
        entries.append(entry)
        offset += data_len
    if offset != total_len:
        raise ValueError(f"clips end at {offset}, total_len {total_len}")
    return entries


def check_frames(frames: dict[int, list[Image.Image]]) -> list[str]:
    """Per-frame sanity: transparent corners, visible content, edge margins."""
    lines = []
    for kind, name, width, height, _count, _ms in CLIP_DEFS:
        for index, img in enumerate(frames[kind]):
            if img.size != (width, height) or img.mode != "RGBA":
                raise ValueError(f"{name}[{index}]: size/mode {img.size} {img.mode}")
            corners = [img.getpixel(p) for p in ((0, 0), (width - 1, 0), (0, height - 1), (width - 1, height - 1))]
            if any(px[3] != 0 for px in corners):
                raise ValueError(f"{name}[{index}]: corner pixel not transparent: {corners}")
            bbox = img.split()[3].getbbox()
            if bbox is None:
                raise ValueError(f"{name}[{index}]: frame is fully transparent")
            left, top, right, bottom = bbox
            margin = min(left, top, width - right, height - bottom)
            if margin < MIN_EDGE_MARGIN:
                raise ValueError(f"{name}[{index}]: alpha margin {margin}px < {MIN_EDGE_MARGIN}px")
            lines.append(f"  {name}[{index}] alpha_bbox={bbox} min_margin={margin}px")
    return lines


def _checkerboard(w: int, h: int, tile: int = 8) -> Image.Image:
    img = Image.new("RGBA", (w, h))
    px = img.load()
    for y in range(h):
        for x in range(w):
            shade = 205 if ((x // tile) + (y // tile)) % 2 == 0 else 165
            px[x, y] = (shade, shade, shade, 255)
    return img


def build_contact_sheet(frames: dict[int, list[Image.Image]]) -> Image.Image:
    pad = 8
    label_h = 34
    row_gap = 10
    rows = []
    sheet_w = pad * 2
    sheet_h = pad
    for kind, name, width, height, _count, frame_ms in CLIP_DEFS:
        row_w = pad + sum(width + pad for _ in frames[kind])
        rows.append((name, frame_ms, width, height, frames[kind]))
        sheet_w = max(sheet_w, row_w)
        sheet_h += height + pad + label_h + row_gap
    sheet = Image.new("RGBA", (sheet_w, sheet_h), (36, 36, 44, 255))
    draw = ImageDraw.Draw(sheet)
    try:
        font = ImageFont.load_default(size=13)
    except TypeError:
        font = ImageFont.load_default()
    y = pad
    for name, frame_ms, width, height, clip_frames in rows:
        x = pad
        for index, img in enumerate(clip_frames):
            cell = _checkerboard(width, height)
            cell.alpha_composite(img)
            sheet.paste(cell, (x, y))
            label_y = y + height + pad // 2
            draw.text((x + 2, label_y), f"{name}[{index}]", fill=(240, 240, 240, 255), font=font)
            draw.text((x + 2, label_y + 16), f"{frame_ms}ms", fill=(180, 180, 200, 255), font=font)
            x += width + pad
        y += height + pad + label_h + row_gap
    return sheet


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--out", default=None, help="output .BIN path (default temp/DORO.BIN)")
    parser.add_argument(
        "--preview",
        nargs="?",
        const=str(DEFAULT_PREVIEW),
        default=str(DEFAULT_PREVIEW),
        metavar="PATH",
        help="contact-sheet PNG path (default temp/doro-contact.png)",
    )
    parser.add_argument("--source", default=None, help="source PNG (default assets/doro/doro-classic.png)")
    args = parser.parse_args(argv)

    source_path = Path(args.source) if args.source else DEFAULT_SOURCE
    out_path = Path(args.out) if args.out else DEFAULT_OUT
    preview_path = Path(args.preview) if args.preview else None

    if not source_path.is_file():
        print(f"error: source not found: {source_path}", file=sys.stderr)
        return 1
    with Image.open(source_path) as opened:
        source = opened.convert("RGBA")

    renderer = FrameRenderer(source)
    frames = build_frames(renderer)
    frame_lines = check_frames(frames)
    blob = pack(frames)
    entries = verify(blob)

    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_bytes(blob)
    print(f"wrote {out_path} ({len(blob)} bytes)")
    print(
        f"header: magic=DORO version=1 clip_count=3 total_len={len(blob)} "
        f"reserved=0 header+table={HEADER_SIZE}B"
    )
    for kind, _r, frame_ms, w, h, count, _r2, data_offset, data_len in entries:
        name = CLIP_DEFS[kind][1]
        print(
            f"  clip kind={kind} {name}: {w}x{h} frames={count} frame_ms={frame_ms} "
            f"data_offset={data_offset} data_len={data_len}"
        )
    print("frames:")
    print("\n".join(frame_lines))

    if preview_path is not None:
        preview_path.parent.mkdir(parents=True, exist_ok=True)
        sheet = build_contact_sheet(frames)
        sheet.save(preview_path)
        print(f"wrote preview {preview_path} ({sheet.size[0]}x{sheet.size[1]})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

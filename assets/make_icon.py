"""Generates the Windows executable icon and the runtime window icon.

Run from the repository root (requires Pillow):

    python assets/make_icon.py

Outputs:
    assets/get-srt-gui.ico         multi-size icon embedded by build.rs
    assets/get-srt-gui-64.rgba     raw RGBA pixels used for the egui viewport
"""

from pathlib import Path

from PIL import Image, ImageDraw

SIZE = 1024
OUT = Path(__file__).resolve().parent


def lerp(start: int, end: int, t: float) -> int:
    return round(start + (end - start) * t)


def draw_icon() -> Image.Image:
    # Rounded-square background with a subtle vertical blue gradient.
    gradient = Image.new("RGBA", (SIZE, SIZE))
    gradient_draw = ImageDraw.Draw(gradient)
    top = (37, 99, 235)
    bottom = (23, 47, 122)
    for y in range(SIZE):
        t = y / (SIZE - 1)
        color = tuple(lerp(a, b, t) for a, b in zip(top, bottom))
        gradient_draw.line((0, y, SIZE, y), fill=color + (255,))

    mask = Image.new("L", (SIZE, SIZE), 0)
    ImageDraw.Draw(mask).rounded_rectangle((0, 0, SIZE - 1, SIZE - 1), radius=220, fill=255)

    icon = Image.new("RGBA", (SIZE, SIZE), (0, 0, 0, 0))
    icon.paste(gradient, (0, 0), mask)

    draw = ImageDraw.Draw(icon)

    # White caption card with two blue text bars: a simple subtitle symbol that
    # still reads at 16x16.
    draw.rounded_rectangle((150, 268, 874, 756), radius=86, fill=(248, 250, 252, 255))
    draw.rounded_rectangle((238, 388, 786, 472), radius=42, fill=(30, 64, 175, 255))
    draw.rounded_rectangle((238, 536, 622, 620), radius=42, fill=(30, 64, 175, 255))

    return icon


def main() -> None:
    icon = draw_icon()

    sizes = [(16, 16), (20, 20), (24, 24), (32, 32), (40, 40), (48, 48), (64, 64), (128, 128), (256, 256)]
    icon.save(OUT / "get-srt-gui.ico", format="ICO", sizes=sizes)

    window_icon = icon.resize((64, 64), Image.Resampling.LANCZOS)
    (OUT / "get-srt-gui-64.rgba").write_bytes(window_icon.tobytes())


if __name__ == "__main__":
    main()

"""Generate the WiS Zalo app icon (src/assets/app_icon.png + app_icon.ico).

Style matches the other WiS apps (WiSTV): dark rounded square, bold white
"WiS" wordmark, product name in light gray underneath.

Usage: python scripts/gen_wis_icon.py   (needs Pillow and Segoe UI fonts on Windows)
"""

from pathlib import Path
import sys

from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parent.parent
ASSETS = ROOT / "src" / "assets"
FONT_DIR = Path("C:/Windows/Fonts")

SS = 1024  # supersampled canvas; downscaled for crisp edges
BG_TOP = (36, 36, 39)
BG_BOTTOM = (22, 22, 24)
BORDER = (58, 58, 62)
WORD = (255, 255, 255)
SUB = (160, 160, 166)
PRODUCT = "Zalo"


def font(name: str, size: int) -> ImageFont.FreeTypeFont:
    return ImageFont.truetype(str(FONT_DIR / name), size)


def render(size: int = SS) -> Image.Image:
    s = size / 1024
    img = Image.new("RGBA", (size, size), (0, 0, 0, 0))

    # Vertical gradient body clipped by a rounded-square mask.
    grad = Image.new("RGBA", (size, size))
    gd = ImageDraw.Draw(grad)
    for y in range(size):
        t = y / (size - 1)
        c = tuple(int(BG_TOP[i] + (BG_BOTTOM[i] - BG_TOP[i]) * t) for i in range(3))
        gd.line([(0, y), (size, y)], fill=c + (255,))
    radius = int(112 * s)
    inset = int(8 * s)
    mask = Image.new("L", (size, size), 0)
    ImageDraw.Draw(mask).rounded_rectangle(
        [inset, inset, size - inset - 1, size - inset - 1], radius=radius, fill=255
    )
    img.paste(grad, (0, 0), mask)

    d = ImageDraw.Draw(img)
    d.rounded_rectangle(
        [inset, inset, size - inset - 1, size - inset - 1],
        radius=radius,
        outline=BORDER + (255,),
        width=max(1, int(6 * s)),
    )

    # "WiS" wordmark.
    f_word = font("segoeuib.ttf", int(330 * s))
    bbox = d.textbbox((0, 0), "WiS", font=f_word, anchor="ls")
    w = bbox[2] - bbox[0]
    d.text(((size - w) / 2 - bbox[0], int(540 * s)), "WiS", font=f_word, fill=WORD, anchor="ls")

    # Product name.
    f_sub = font("segoeui.ttf", int(150 * s))
    bbox = d.textbbox((0, 0), PRODUCT, font=f_sub, anchor="ls")
    w = bbox[2] - bbox[0]
    d.text(((size - w) / 2 - bbox[0], int(800 * s)), PRODUCT, font=f_sub, fill=SUB, anchor="ls")
    return img


def main() -> int:
    big = render()
    png = big.resize((256, 256), Image.LANCZOS)
    png.save(ASSETS / "app_icon.png")
    big.resize((256, 256), Image.LANCZOS).save(
        ASSETS / "app_icon.ico",
        sizes=[(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)],
    )
    big.resize((512, 512), Image.LANCZOS).save(ROOT / "docs" / "assets" / "wis-zalo-icon-512.png")
    print("wrote", ASSETS / "app_icon.png", ASSETS / "app_icon.ico")
    return 0


if __name__ == "__main__":
    sys.exit(main())

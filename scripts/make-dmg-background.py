#!/usr/bin/env python3
"""Draws assets/dmg-background.png and @2x (needs Pillow and the Poppins Bold font).

    python3 scripts/make-dmg-background.py /path/to/Poppins-Bold.ttf

Positions match the create-dmg options in scripts/release.sh.
"""
import sys
from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter, ImageFont

FONT = sys.argv[1] if len(sys.argv) > 1 else "Poppins-Bold.ttf"
S = 2                     # draw at 2x
W, H = 600, 580           # window size in points
ICON_Y = 236
BLUR = 0.15 * 15            # "15%" of a 15 pt Gaussian blur; raise 15 to soften more


def px(*values):
    return tuple(round(v * S) for v in values)


def font(size):
    return ImageFont.truetype(FONT, size * S)


def gradient(size, top, bottom):
    mask = Image.linear_gradient("L").rotate(45).crop((48, 48, 208, 208)).resize(size)
    return Image.composite(Image.new("RGB", size, bottom), Image.new("RGB", size, top), mask)


def rounded(size, radius):
    mask = Image.new("L", size)
    ImageDraw.Draw(mask).rounded_rectangle((0, 0, size[0] - 1, size[1] - 1), radius, fill=255)
    return mask


def waves(d, w, h, c):
    for i in range(6):
        y = h * (0.12 + i * 0.1)
        d.line([(0, y + h * 0.2), (w * 0.3, y - h * 0.08), (w * 0.65, y + h * 0.16), (w, y - h * 0.1)],
               fill=c, width=6 * S, joint="curve")


def rings(d, w, h, c):
    for r in range(1, 7):
        r *= w * 0.11
        d.ellipse((w * 0.75 - r, h * 0.3 - r, w * 0.75 + r, h * 0.3 + r), outline=c, width=5 * S)


def sun(d, w, h, c):
    d.ellipse((w * 0.45, -h * 0.25, w * 1.1, h * 0.65), fill=c)
    for i in range(4):
        d.rectangle((w * 0.4, h * (0.25 + i * 0.1), w, h * (0.25 + i * 0.1) + (i + 1) * 2 * S), fill=(0, 0, 0, 90))


def bars(d, w, h, c):
    for i, level in enumerate((0.3, 0.55, 0.4, 0.75, 0.5, 0.65, 0.35, 0.6)):
        x = w * (0.4 + i * 0.075)
        d.rounded_rectangle((x, h * (0.8 - level), x + w * 0.045, h * 0.8), w * 0.02, fill=c)


def shapes(d, w, h, c):
    d.polygon([(w * 0.55, h * 0.1), (w * 0.95, h * 0.75), (w * 0.3, h * 0.55)], fill=c)
    d.ellipse((w * 0.68, h * 0.05, w * 0.92, h * 0.45), fill=c)


def card(canvas, box, title, top, bottom, art):
    x, y, w, h = px(*box)
    cover = gradient((w, h), top, bottom).convert("RGBA")
    layer = Image.new("RGBA", (w, h))
    art(ImageDraw.Draw(layer), w, h, (255, 255, 255, 80))
    cover.alpha_composite(layer)
    d = ImageDraw.Draw(cover)
    lines = title.split() if w < 500 else [title]
    size = 22
    for i, line in enumerate(reversed(lines)):
        d.text((14 * S, h - 12 * S - i * 25 * S), line, font=font(size), fill="white", anchor="ls")
    canvas.paste(cover, (x, y), rounded((w, h), 10 * S))


base = Image.new("RGB", px(W, H), (18, 18, 18))
card(base, (12, 10, 184, 148), "Weekly Exploration", (80, 56, 220), (20, 170, 160), waves)
card(base, (208, 10, 184, 148), "Weekly Jams", (232, 60, 110), (120, 30, 140), rings)
card(base, (404, 10, 184, 148), "Daily Jams", (245, 150, 30), (200, 40, 60), sun)
card(base, (12, 366, 282, 104), "On Repeat", (30, 185, 90), (10, 80, 110), bars)
card(base, (306, 366, 282, 104), "Fresh Releases", (40, 120, 240), (190, 60, 200), shapes)

image = base.filter(ImageFilter.GaussianBlur(BLUR * S))

# Frosted panel; it stays light because Finder draws black icon labels
box = px(40, ICON_Y - 68, W - 40, ICON_Y + 120)
size = (box[2] - box[0], box[3] - box[1])
frost = base.filter(ImageFilter.GaussianBlur(28 * S)).crop(box)
frost = Image.blend(frost, Image.new("RGB", size, "white"), 0.85)
image.paste(frost, box[:2], rounded(size, 36 * S))

d = ImageDraw.Draw(image)
y = ICON_Y + 16
for points in ([(260, y), (340, y)], [(318, y - 13), (340, y), (318, y + 13)]):
    d.line([px(*p) for p in points], fill=(70, 70, 75), width=4 * S, joint="curve")
    for p in (points[0], points[-1]):
        d.ellipse((*px(p[0] - 2, p[1] - 2), *px(p[0] + 2, p[1] + 2)), fill=(70, 70, 75))

d.text(px(W / 2, 498), "To install Explr,", font=font(20), fill="white", anchor="mm")
d.text(px(W / 2, 524), "drag the icon into the Applications folder", font=font(13),
       fill=(185, 185, 185), anchor="mm")

assets = Path(__file__).resolve().parent.parent / "assets"
image.save(assets / "dmg-background@2x.png", dpi=(144, 144))
image.resize((W, H), Image.LANCZOS).save(assets / "dmg-background.png", dpi=(72, 72))

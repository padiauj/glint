"""Generate every form of the Glint logo from one description of its geometry.

    python assets/make-logo.py        (needs Pillow)

Writes, next to this file: logo.svg (single colour, follows the text colour),
logo-light.svg / logo-dark.svg (coloured, for light / dark backgrounds),
icon.png and icon.ico (the app icon), Glint.icns (the macOS app icon), and
../icon.svg (the app icon as vector).

The mark is a "G" made of three pieces on a 45-degree grid:

  V    the bowl: a chevron 160 wide and 70 thick
  TOP  the upper-left stroke: a band about as thick as the bowl, running up to the
       centre line, separated from the bowl by a channel of 10
  SPUR the crossbar: a right triangle sitting in the bowl, separated from it by
       the same channel, and from the stroke by a hairline of 2

Coordinates are in design units with the origin at the top-left of the mark.
"""
from pathlib import Path
from PIL import Image, ImageDraw

WIDTH, HEIGHT = 160, 234
V = [(0, 84), (80, 164), (160, 84), (160, 154), (80, 234), (0, 154)]
TOP = [(79, 0), (79, 72), (38.5, 112.5), (2.5, 76.5)]
SPUR = [(81, 82), (152, 82), (81, 153)]

# Colours from the Atto logo: a neutral that flips with the background, and
# its red as the single accent, on the spur. (`None` means neutral.)
INK, PAPER = "#202029", "#F4F0E4"
RED = "#E95742"
PIECES = [("bowl", V, None), ("stroke", TOP, None), ("spur", SPUR, RED)]

HERE = Path(__file__).resolve().parent


def points(poly, scale=1.0, dx=0.0, dy=0.0):
    return " ".join(f"{x * scale + dx:g},{y * scale + dy:g}" for x, y in poly)


def mark_svg(neutral, colored=True, title="Glint"):
    body = "\n".join(
        f'  <polygon id="{name}" fill="{(color if colored else None) or neutral}" points="{points(poly)}" />'
        for name, poly, color in PIECES
    )
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {WIDTH} {HEIGHT}" aria-labelledby="title">\n'
        f'  <title id="title">{title}</title>\n{body}\n</svg>\n'
    )


def icon_svg():
    # Same proportions as Atto's app icon: a paper-coloured rounded square.
    scale = 560 / HEIGHT
    dx, dy = (1024 - WIDTH * scale) / 2, (1024 - HEIGHT * scale) / 2
    body = "\n".join(
        f'  <polygon id="{name}" fill="{color or INK}" points="{points(poly, scale, dx, dy)}" />'
        for name, poly, color in PIECES
    )
    return (
        '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024" aria-labelledby="title">\n'
        '  <title id="title">Glint</title>\n'
        f'  <rect x="100" y="100" width="824" height="824" rx="185" fill="{PAPER}" />\n{body}\n</svg>\n'
    )


# macOS draws app icons on a grid: the tile is 824 of the 1024 px canvas, and
# the Dock and Finder expect that margin, so a full-bleed tile looks too big.
MAC_MARGIN = 100 / 1024


def icon_png(size, supersample=8, margin=0.0):
    """The app icon as pixels. By default the tile fills the canvas: at 16 px
    there is nothing to spare for a margin (Windows icons have none)."""
    s = size * supersample
    im = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    d = ImageDraw.Draw(im)
    m = s * margin
    tile = s - 2 * m
    d.rounded_rectangle([m, m, s - 1 - m, s - 1 - m], radius=tile * 0.22, fill=PAPER)
    scale = tile * 0.70 / HEIGHT
    dx, dy = (s - WIDTH * scale) / 2, (s - HEIGHT * scale) / 2
    for _, poly, color in PIECES:
        d.polygon([(x * scale + dx, y * scale + dy) for x, y in poly], fill=color or INK)
    return im.resize((size, size), Image.LANCZOS)


def main():
    (HERE / "logo.svg").write_text(mark_svg("currentColor", colored=False), encoding="utf-8")
    (HERE / "logo-light.svg").write_text(mark_svg(INK), encoding="utf-8")
    (HERE / "logo-dark.svg").write_text(mark_svg(PAPER), encoding="utf-8")
    (HERE.parent / "icon.svg").write_text(icon_svg(), encoding="utf-8")
    icon_png(256).save(HERE / "icon.png")
    sizes = [16, 20, 24, 32, 40, 48, 64, 128, 256]
    frames = [icon_png(n) for n in sizes]
    frames[-1].save(HERE / "icon.ico", format="ICO", append_images=frames[:-1], sizes=[(n, n) for n in sizes])
    mac = [icon_png(n, margin=MAC_MARGIN) for n in (16, 32, 64, 128, 256, 512, 1024)]
    mac[-1].save(HERE / "Glint.icns", format="ICNS", append_images=mac[:-1])
    print("wrote logo.svg, logo-light.svg, logo-dark.svg, icon.png, icon.ico, Glint.icns and ../icon.svg")


if __name__ == "__main__":
    main()

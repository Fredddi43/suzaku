#!/usr/bin/env python3
"""Generate Suzaku app icons for iOS, Android, Desktop, Website, Browser Extension, and the store listing.

Master 1024x1024 opaque RGB source icons live in:
  - assets/icons/suzaku-icon-light.png (default light icon)
  - assets/icons/suzaku-icon-dark.png  (dark-mode variant)

Usage:
  uv run --with pillow python3 scripts/generate_app_icons.py
  # Or to refresh master PNGs from external source art first:
  uv run --with pillow python3 scripts/generate_app_icons.py \
      --light-source /path/to/light.jpg --dark-source /path/to/dark.jpg
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
from PIL import Image, ImageFilter

REPO_ROOT = Path(__file__).resolve().parent.parent

MASTER_LIGHT = REPO_ROOT / "assets/icons/suzaku-icon-light.png"
MASTER_DARK = REPO_ROOT / "assets/icons/suzaku-icon-dark.png"

IOS_APPICON_DIR = REPO_ROOT / "mobile/ios/NitroUI/Assets.xcassets/AppIcon.appiconset"
ANDROID_RES_DIR = REPO_ROOT / "mobile/android/app/src/main/res"
DESKTOP_ASSETS_DIR = REPO_ROOT / "crates/phoenix-desktop/assets"
WEBSITE_ASSETS_DIR = REPO_ROOT / "website/assets"
BROWSER_EXTENSION_ICONS_DIR = REPO_ROOT / "extensions/browser/icons"
STORE_LISTING_IMAGES_DIR = REPO_ROOT / "fastlane/metadata/android/en-US/images"

DESKTOP_PNG_SIZES = (64, 256, 512)
WINDOWS_ICO_SIZES = (256, 128, 64, 48, 32, 24, 16)
BROWSER_EXTENSION_PNG_SIZES = (16, 32, 48, 128)
ANDROID_MIPMAP_SIZES = (
    ("mipmap-mdpi", 48),
    ("mipmap-hdpi", 72),
    ("mipmap-xhdpi", 96),
    ("mipmap-xxhdpi", 144),
    ("mipmap-xxxhdpi", 192),
)


def load_opaque_1024(path: Path) -> Image.Image:
    """Load an image as 1024x1024 opaque RGB (no alpha channel)."""
    img = Image.open(path)
    if img.mode in ("RGBA", "LA") or "transparency" in img.info:
        bg = Image.new("RGB", img.size, (255, 255, 255))
        rgba = img.convert("RGBA")
        bg.paste(rgba, mask=rgba.split()[3])
        img = bg
    else:
        img = img.convert("RGB")
    if img.size != (1024, 1024):
        img = img.resize((1024, 1024), Image.Resampling.LANCZOS)
    return img


def save_opaque_rgb_png(img: Image.Image, dest: Path) -> None:
    """Save an opaque 8-bit RGB PNG (strictly no alpha channel or tRNS chunk)."""
    dest.parent.mkdir(parents=True, exist_ok=True)
    rgb = img.convert("RGB")
    rgb.save(dest, format="PNG", optimize=True)


def make_squircle_mask(size: int, exponent: float = 5.0, supersample: int = 4) -> Image.Image:
    """Create a smooth, anti-aliased superellipse (squircle) alpha mask."""
    hi = size * supersample
    half = (hi - 1) / 2.0
    # Slight inset of 0.5 hi-res px so anti-aliasing does not clip against the edge.
    radius = half - 0.5
    mask = Image.new("L", (hi, hi), 0)
    px = mask.load()
    assert px is not None

    # Precompute 1D normalized |coord|^n values for speed.
    coords = [abs(i - half) / radius for i in range(hi)]
    pow_coords = [c**exponent for c in coords]

    for y in range(hi):
        py = pow_coords[y]
        for x in range(hi):
            val = pow_coords[x] + py
            if val <= 1.0:
                px[x, y] = 255

    return mask.resize((size, size), Image.Resampling.BOX)


def make_squircle_icon(source_rgb: Image.Image, size: int, *, dark: bool = False) -> Image.Image:
    """Render a crisp squircle-masked RGBA icon with a subtle perimeter stroke."""
    base = source_rgb.resize((size, size), Image.Resampling.LANCZOS).convert("RGBA")
    mask = make_squircle_mask(size, exponent=5.0, supersample=4)

    # Add a very subtle inner hairline inside the perimeter: a dark hairline keeps the light
    # porcelain tile defined on white taskbars/light themes, while a light hairline keeps the
    # dark obsidian tile cleanly defined against pitch-black dark sidebars without looking harsh.
    border_alpha = Image.new("L", (size, size), 0)
    outer_px = mask.load()
    border_px = border_alpha.load()
    assert outer_px is not None and border_px is not None

    inset = max(1, round(size / 128))
    inner_size = max(1, size - inset * 2)
    inner_mask = Image.new("L", (size, size), 0)
    inner_small = make_squircle_mask(inner_size, exponent=5.0, supersample=4)
    inner_mask.paste(inner_small, (inset, inset))
    inner_px = inner_mask.load()
    assert inner_px is not None

    if dark:
        stroke_rgb = (255, 255, 255, 0)
        stroke_strength = 0.10 if size <= 64 else 0.08
    else:
        stroke_rgb = (24, 20, 18, 0)
        stroke_strength = 0.12 if size <= 64 else 0.09
    for y in range(size):
        for x in range(size):
            diff = max(0, outer_px[x, y] - inner_px[x, y])
            if diff:
                border_px[x, y] = int(round(diff * stroke_strength))

    stroke_layer = Image.new("RGBA", (size, size), stroke_rgb)
    stroke_layer.putalpha(border_alpha)
    composed = Image.alpha_composite(base, stroke_layer)
    composed.putalpha(mask)
    return composed


def make_android_adaptive_foreground(source_rgb: Image.Image, canvas_size: int = 432) -> Image.Image:
    """Build a 432x432 (108dp @ xxxhdpi) adaptive foreground with seamless porcelain bleed.

    The bird is scaled to sit comfortably inside Android's 66dp (264px) safe circle,
    and the outer bleed smoothly extends the exact perimeter color of the scaled art
    outward so there is zero visible square edge or double-framing under any mask.
    """
    # Scale source to 280x280 (~64.8% of 432): bird max radius ~129px < 132px (33dp safe zone).
    art_size = 280
    art = source_rgb.resize((art_size, art_size), Image.Resampling.LANCZOS).convert("RGB")
    offset = (canvas_size - art_size) // 2

    # Build a clamp-extended canvas from the exact perimeter pixels of `art` so the seam
    # has zero color discontinuity, then softly blur the extended background bleed.
    canvas = Image.new("RGB", (canvas_size, canvas_size))
    apx = art.load()
    cpx = canvas.load()
    assert apx is not None and cpx is not None

    max_idx = art_size - 1
    for y in range(canvas_size):
        sy = min(max(y - offset, 0), max_idx)
        for x in range(canvas_size):
            sx = min(max(x - offset, 0), max_idx)
            cpx[x, y] = apx[sx, sy]

    canvas = canvas.filter(ImageFilter.GaussianBlur(radius=14))

    # Feather the outer 24px porcelain margin of `art` smoothly over the blurred extension.
    feather = 24.0
    alpha = Image.new("L", (art_size, art_size), 255)
    alpx = alpha.load()
    assert alpx is not None
    for y in range(art_size):
        dy = min(y, art_size - 1 - y)
        for x in range(art_size):
            dx = min(x, art_size - 1 - x)
            d = min(dx, dy)
            if d < feather:
                t = max(0.0, min(1.0, d / feather))
                s = t * t * (3.0 - 2.0 * t)
                alpx[x, y] = int(round(s * 255.0))

    art_rgba = art.convert("RGBA")
    art_rgba.putalpha(alpha)

    out = canvas.convert("RGBA")
    out.alpha_composite(art_rgba, dest=(offset, offset))
    return out.convert("RGB")


def generate_ios_icons(light_rgb: Image.Image, dark_rgb: Image.Image) -> None:
    """Write iOS 1024x1024 opaque light + dark AppIcon PNGs and Contents.json."""
    save_opaque_rgb_png(light_rgb, IOS_APPICON_DIR / "AppIcon.png")
    save_opaque_rgb_png(dark_rgb, IOS_APPICON_DIR / "AppIcon-Dark.png")

    contents = {
        "images": [
            {
                "filename": "AppIcon.png",
                "idiom": "universal",
                "platform": "ios",
                "size": "1024x1024",
            },
            {
                "appearances": [
                    {
                        "appearance": "luminosity",
                        "value": "dark",
                    }
                ],
                "filename": "AppIcon-Dark.png",
                "idiom": "universal",
                "platform": "ios",
                "size": "1024x1024",
            },
        ],
        "info": {
            "author": "xcode",
            "version": 1,
        },
    }
    contents_path = IOS_APPICON_DIR / "Contents.json"
    contents_path.write_text(
        json.dumps(contents, indent=2, separators=(",", " : ")) + "\n",
        encoding="utf-8",
    )


def generate_desktop_icons(light_rgb: Image.Image, dark_rgb: Image.Image) -> None:
    """Write light & dark desktop squircle PNGs (64, 256, 512) and multi-resolution Windows ICO."""
    DESKTOP_ASSETS_DIR.mkdir(parents=True, exist_ok=True)

    for size in DESKTOP_PNG_SIZES:
        light_icon = make_squircle_icon(light_rgb, size)
        light_icon.save(DESKTOP_ASSETS_DIR / f"suzaku-icon-{size}.png", format="PNG", optimize=True)
        dark_icon = make_squircle_icon(dark_rgb, size, dark=True)
        dark_icon.save(
            DESKTOP_ASSETS_DIR / f"suzaku-icon-dark-{size}.png",
            format="PNG",
            optimize=True,
        )

    ico_frames = [make_squircle_icon(light_rgb, size) for size in WINDOWS_ICO_SIZES]
    ico_frames[0].save(
        DESKTOP_ASSETS_DIR / "suzaku.ico",
        format="ICO",
        bitmap_format="bmp",
        sizes=[(s, s) for s in WINDOWS_ICO_SIZES],
        append_images=ico_frames[1:],
    )


def generate_android_icons(light_rgb: Image.Image) -> None:
    """Write Android adaptive icon foreground and density-bucket mipmap PNGs."""
    fg = make_android_adaptive_foreground(light_rgb, canvas_size=432)
    fg_path = ANDROID_RES_DIR / "drawable-nodpi/suzaku_launcher.webp"
    fg_path.parent.mkdir(parents=True, exist_ok=True)
    fg.save(fg_path, format="WEBP", lossless=True, quality=100, method=6)

    for bucket, size in ANDROID_MIPMAP_SIZES:
        out_path = ANDROID_RES_DIR / bucket / "ic_launcher.png"
        out_path.parent.mkdir(parents=True, exist_ok=True)
        icon = make_squircle_icon(light_rgb, size)
        icon.save(out_path, format="PNG", optimize=True)


def generate_website_icons(light_rgb: Image.Image, dark_rgb: Image.Image) -> None:
    """Write light/dark favicons and opaque Apple touch icon for the static site."""
    if not (REPO_ROOT / "website").is_dir():
        return
    WEBSITE_ASSETS_DIR.mkdir(parents=True, exist_ok=True)
    make_squircle_icon(light_rgb, 32).save(WEBSITE_ASSETS_DIR / "favicon-32.png", format="PNG", optimize=True)
    make_squircle_icon(dark_rgb, 32).save(WEBSITE_ASSETS_DIR / "favicon-dark-32.png", format="PNG", optimize=True)
    make_squircle_icon(light_rgb, 192).save(WEBSITE_ASSETS_DIR / "favicon-192.png", format="PNG", optimize=True)
    apple_touch = light_rgb.resize((180, 180), Image.Resampling.LANCZOS)
    save_opaque_rgb_png(apple_touch, WEBSITE_ASSETS_DIR / "apple-touch-icon.png")


def generate_browser_extension_icons(light_rgb: Image.Image) -> None:
    """Write Manifest V3 browser extension squircle PNGs (16, 32, 48, 128)."""
    if not (REPO_ROOT / "extensions/browser").is_dir():
        return
    BROWSER_EXTENSION_ICONS_DIR.mkdir(parents=True, exist_ok=True)
    for size in BROWSER_EXTENSION_PNG_SIZES:
        make_squircle_icon(light_rgb, size).save(
            BROWSER_EXTENSION_ICONS_DIR / f"icon-{size}.png",
            format="PNG",
            optimize=True,
        )


def generate_store_listing_icon(light_rgb: Image.Image) -> None:
    """Write the opaque 512x512 Fastlane listing icon read by IzzyOnDroid and F-Droid clients."""
    icon = light_rgb.resize((512, 512), Image.Resampling.LANCZOS)
    save_opaque_rgb_png(icon, STORE_LISTING_IMAGES_DIR / "icon.png")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--light-source", type=Path, help="Optional light source image to import into assets/icons/")
    parser.add_argument("--dark-source", type=Path, help="Optional dark source image to import into assets/icons/")
    args = parser.parse_args()

    if args.light_source is not None:
        save_opaque_rgb_png(load_opaque_1024(args.light_source), MASTER_LIGHT)
    if args.dark_source is not None:
        save_opaque_rgb_png(load_opaque_1024(args.dark_source), MASTER_DARK)

    light_rgb = load_opaque_1024(MASTER_LIGHT)
    dark_rgb = load_opaque_1024(MASTER_DARK)

    generate_ios_icons(light_rgb, dark_rgb)
    generate_desktop_icons(light_rgb, dark_rgb)
    generate_android_icons(light_rgb)
    generate_website_icons(light_rgb, dark_rgb)
    generate_browser_extension_icons(light_rgb)
    generate_store_listing_icon(light_rgb)
    print("Generated all Suzaku app icons successfully.")


if __name__ == "__main__":
    main()

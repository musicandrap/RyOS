#!/usr/bin/env python3
"""Create low-resolution contact sheets for visual QA."""

from pathlib import Path
import sys

from PIL import Image, ImageDraw


root = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else Path(__file__).resolve().parent / "rendered"
page_paths = sorted(root.glob("page-*.png"), key=lambda path: int(path.stem.split("-")[-1]))
images = [Image.open(path).convert("RGB") for path in page_paths]
thumbs = []
for page_no, image in enumerate(images, 1):
    thumb = image.copy()
    thumb.thumbnail((300, 425))
    card = Image.new("RGB", (320, 465), "white")
    card.paste(thumb, ((320 - thumb.width) // 2, 20))
    ImageDraw.Draw(card).text((160, 445), str(page_no), fill="black", anchor="mm")
    thumbs.append(card)

for batch in range((len(thumbs) + 8) // 9):
    subset = thumbs[batch * 9:(batch + 1) * 9]
    sheet = Image.new("RGB", (960, 1395), "#bdbdbd")
    for index, thumb in enumerate(subset):
        sheet.paste(thumb, ((index % 3) * 320, (index // 3) * 465))
    sheet.save(root / f"contact-{batch + 1}.png")

print(f"pages={len(images)} sheets={(len(thumbs) + 8) // 9}")

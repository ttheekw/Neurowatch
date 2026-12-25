"""Makes glyphs.bin, the lettering of the composite views (run by hand).

    QT_QPA_PLATFORM=offscreen .venv/bin/python make_glyphs.py

Printable ASCII in Noto Sans (SIL Open Font License 1.1), 48 px, as coverage:
one byte line height, 95 bytes glyph widths, then each glyph's rows, four bits
a pixel (first pixel in the high half), every glyph starting on a new byte.
"""

from __future__ import annotations

from pathlib import Path

from PySide6.QtCore import QPointF, Qt
from PySide6.QtGui import QFont, QFontMetrics, QGuiApplication, QImage, QPainter

app = QGuiApplication([])
font = QFont("Noto Sans")
font.setPixelSize(48)
font.setWeight(QFont.Weight.Medium)
metrics = QFontMetrics(font)
height = metrics.ascent() + metrics.descent()
widths, body = bytearray(), bytearray()
for code in range(32, 127):
    width = metrics.horizontalAdvance(chr(code))
    image = QImage(width, height, QImage.Format.Format_ARGB32_Premultiplied)
    image.fill(Qt.GlobalColor.transparent)
    painter = QPainter(image)
    painter.setRenderHint(QPainter.RenderHint.TextAntialiasing)
    painter.setFont(font)
    painter.setPen(Qt.GlobalColor.white)
    painter.drawText(QPointF(0, metrics.ascent()), chr(code))
    painter.end()
    row = [image.pixelColor(x, y).alpha() >> 4 for y in range(height) for x in range(width)]
    row += [0] * (len(row) % 2)
    widths.append(width)
    body += bytes(a << 4 | b for a, b in zip(row[::2], row[1::2], strict=True))
out = Path(__file__).with_name("glyphs.bin")
out.write_bytes(bytes([height]) + widths + body)
print(out, height, out.stat().st_size)

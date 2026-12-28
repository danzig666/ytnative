"""Add combining marks that fancy text puts on every letter to crates/app/pkg/appfont.ttf and
appfont-bold.ttf: the strokes U+0335 (short) and U+0336 (long) of struck-through text ("A̶m̶a̶z̶i̶n̶g̶"),
the underlines U+0331, U+0332 and U+0333 (double), the overline U+0305 and the wavy underline
U+0330. Inter has none of them, so each one drew as a box after its letter.

The television's SDL2_ttf has no shaper, so a mark is not placed over its letter by GPOS: like
Inter's own U+0338, the glyph has no advance and its outline lies to the LEFT of the pen, over the
letter before it. The long stroke is about as wide as a wide letter, so the strokes of neighbouring
letters join into one line.

    python tools/add-strike-marks.py        (needs fontTools; running it again changes nothing)
"""
import os
from fontTools.ttLib import TTFont
from fontTools.pens.transformPen import TransformPen
from fontTools.pens.ttGlyphPen import TTGlyphPen

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
# (codepoint, glyph name, left edge, right edge, height of the bars' bottoms: None is the strikeout's)
# in font units (2048 per em).
MARKS = [
    (0x0335, 'uni0335', -950, -150, [None]), (0x0336, 'uni0336', -1400, 0, [None]),
    (0x0305, 'uni0305', -1200, 0, [1640]), (0x0331, 'uni0331', -950, -150, [-330]),
    (0x0332, 'uni0332', -1200, 0, [-330]), (0x0333, 'uni0333', -1200, 0, [-330, -560]),
]
# The wavy underline is Inter's own tilde, as in its "ḛ", centred under a letter of usual width.
WAVE, WAVE_CENTRE = (0x0330, 'uni0330'), -560

for name in ('appfont.ttf', 'appfont-bold.ttf'):
    path = os.path.join(ROOT, 'crates', 'app', 'pkg', name)
    font = TTFont(path)
    os2 = font['OS/2']
    order = font.getGlyphOrder()
    added = 0
    def add(cp, glyph, outline, left):
        order.append(glyph)
        font['glyf'][glyph] = outline
        font['hmtx'][glyph] = (0, left)
        for table in font['cmap'].tables:
            if table.isUnicode():
                table.cmap[cp] = glyph

    for cp, glyph, x0, x1, bars in MARKS:
        if glyph in order:
            continue
        pen = TTGlyphPen(None)
        for bottom in bars:
            y0 = os2.yStrikeoutPosition - os2.yStrikeoutSize // 2 if bottom is None else bottom
            y1 = y0 + os2.yStrikeoutSize
            pen.moveTo((x0, y0))
            pen.lineTo((x0, y1))
            pen.lineTo((x1, y1))
            pen.lineTo((x1, y0))
            pen.closePath()
        add(cp, glyph, pen.glyph(), x0)
        added += 1
    if WAVE[1] not in order:
        glyf = font['glyf']
        tilde, dy = next((c.glyphName, c.y) for c in glyf[font.getBestCmap()[0x1E1B]].components if c.y)
        g = glyf[tilde]
        dx = WAVE_CENTRE - (g.xMin + g.xMax) // 2
        pen = TTGlyphPen(font.getGlyphSet())
        glyf[tilde].draw(TransformPen(pen, (1, 0, 0, 1, dx, dy)), glyf)
        add(*WAVE, pen.glyph(), g.xMin + dx)
        added += 1
    if added:
        font.setGlyphOrder(order)
        font.save(path)
    print(f'{name}: {added} glyph(s) added')

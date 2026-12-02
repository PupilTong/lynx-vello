# Text test fixtures

`Ahem.ttf` is the CSS Working Group's deterministic test font, vendored from
the web-platform-tests repository at `fonts/Ahem.ttf` (SHA-256
`b719ecb31c5b21fc573c03f6421c74ac63c271a5a3ff841e34f9705fb94b8448`).
Every printable glyph is one em wide, which makes text-layout geometry exact
and independent of fonts installed on the test host.

The web-platform-tests project distributes this fixture under its 3-Clause
BSD license. Copyright web-platform-tests contributors. See
<https://github.com/web-platform-tests/wpt/blob/master/LICENSE.md>.

`Roboto-Regular.ttf` is the second text fixture, vendored from
<https://github.com/googlefonts/roboto-2> at `src/hinted/Roboto-Regular.ttf`
(SHA-256
`56a45233d29f11b4dfb86d248e921939d115778f87325e7ae8cc108383d6664d`).
Ahem's glyphs are solid em squares, which is what makes it exact — and also
what makes it useless for reviewing *rendering*: a screenshot of Ahem text
says nothing about antialiasing, glyph outlines, synthesis, or how decorations
sit against real letterforms. Roboto covers that half. It is committed rather
than resolved from the host so the screenshot goldens stay identical across
machines; nothing in the engine depends on it, and it is Android's system
font, so it is also representative of what Lynx apps actually render with.

Google distributes Roboto under the Apache License 2.0, reproduced verbatim
in `Roboto.LICENSE.txt`. Copyright 2015 Google Inc.

`NotoColorEmoji-CBTF-Subset.ttf` is a four-glyph subset of Noto Color Emoji
(U+2705, U+1F440, U+1F389, U+1F920) whose glyphs are PNG bitmaps in `CBDT`
and `CBLC` tables, vendored from <https://github.com/linebender/vello> at
commit `a9636048f7e1b9ffcde21de86afc01846e306b88`, path
`examples/assets/noto_color_emoji/NotoColorEmoji-CBTF-Subset.ttf` (SHA-256
`b505bbd72ed997810e346931fa31f3bc59d1e131080182de959c4978ea20eb45`). It is
what `terminus`'s rasterizer tests draw a PNG bitmap glyph with: the color
emoji fonts installed on a host differ between machines, and a CI host may
have none. `NotoColorEmoji-Subset.ttf` holds the same four glyphs as `COLR`
color glyphs, from the same commit at
`examples/assets/noto_color_emoji/NotoColorEmoji-Subset.ttf` (SHA-256
`467e3e7074b6cdf8bbb7795124eb88f87a08934f1446d5716795554cfb6e00cb`); the
rasterizer tests draw a `COLR` glyph with it.

Google distributes Noto Color Emoji under the SIL Open Font License 1.1,
reproduced verbatim in `NotoColorEmoji.LICENSE.txt`. Copyright 2021 Google
Inc.

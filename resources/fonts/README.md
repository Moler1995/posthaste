# Bundled interface face

`Posthaste Sans SC` is the application's interface family in every language. It
is built from Noto Sans SC and shipped inside the executable, so covered Han and
Latin text never depends on the platform's font substitution.

## Upstream

- Font: Noto Sans SC, `NotoSansSC[wght].ttf` (variable, `wght` 100–900)
- Source: <https://github.com/google/fonts/tree/main/ofl/notosanssc>
- Retrieved: 2026-11-30
- Source SHA-256: `a3041811a78c361b1de50f953c805e0244951c21c5bd412f7232ef0d899af0da`
- Licence: SIL Open Font License 1.1 (`OFL.txt`). The upstream copyright is
  Adobe's and the reserved font name is `Source`; the family is renamed to
  `Posthaste Sans SC` as the licence requires for modified versions.

## Generated files

| File | Weight | Size | SHA-256 |
| --- | --- | --- | --- |
| `PosthasteSansSC-Regular.ttf` | 400 | 2.39 MiB | `1d64ab61ee3600a9c025f90628b37cf573d0c202de26d7477d4a2004ba846586` |
| `PosthasteSansSC-SemiBold.ttf` | 600 | 2.39 MiB | `ea69154f2802567de479835764b5bcdd16f871f4ec315f348684fca54b2eb8dc` |

Release impact: the portable Windows executable grew from 36,752,896 to
42,479,616 bytes (5.46 MiB), roughly the two subsets (4.78 MiB) plus ordinary
build variance. `OFL.txt` ships next to it and is listed in `SHA256SUMS`.

Coverage: GB2312 Han characters, Latin-1 and Latin Extended, combining marks,
general punctuation, currency, arrows, mathematical operators, box drawing,
geometric shapes, miscellaneous symbols, CJK punctuation, and halfwidth/fullwidth
forms. Characters outside the subset fall back to an installed Han-capable
family.

## Regenerating

The binaries are checked in; the build never runs the generator.

```
python -m venv .venv
.venv/Scripts/python -m pip install fonttools
.venv/Scripts/python tools/fonts/make-fonts.py \
    --source path/to/NotoSansSC[wght].ttf \
    --ofl path/to/OFL.txt \
    --out resources/fonts
```

The generator instances the variable font at each weight, subsets it, renames
name IDs 1, 4, 6, 16, and 17, and writes `OFL.txt` next to the binaries. It also
records each file's size and family for verification. `fonttools` 4.69.1
produced the checked-in files.

## Licence

`OFL.txt` ships with every release archive. Changing the family name is
mandatory: the upstream reserved font name is `Source`.

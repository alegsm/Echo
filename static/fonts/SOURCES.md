# Bundled font sources

These fonts come from the Google Fonts repository under the included SIL Open Font License 1.1 files. Both notices declare no Reserved Font Names and classify format conversion as a Modified Version; the original notices, copyright and embedded attribution are preserved unchanged.

| Shipped file | Shipped SHA-256 | Source file | Source commit | Source SHA-256 |
|---|---|---|---|---|
| `Inter-Variable.woff2` | `23bcaa58fa90cdc9f4a7e24a31fec6a8afaf4d6aa11cade65e8c76773d73fb43` | `Inter-Variable.ttf` | [`0b58fb3`](https://github.com/google/fonts/commit/0b58fb370093f9a9f4ff785d94405710b79de67c) | `29160a80ff49ddcab2c97711247e08b1fab27a484a329ce8b813d820dc559031` |
| `JetBrainsMono-Variable.woff2` | `11038e282dd7cb983dfc4e565017f37a91041c073c8929771fb6e64d27814396` | `JetBrainsMono-Variable.ttf` | [`6e4b84c`](https://github.com/google/fonts/commit/6e4b84c976cadb3c49a40fd9a1c203e4f7fcf2da) | `48715a42ec242c21e9f02692891e147d022299a52e48d5e413e1a942193ffeda` |

The source commits predate Echo's 72-hour dependency cutoff. Each shipped `.woff2` file is a full offline WOFF2 conversion of the corresponding source `.ttf` file from Echo commit `204d104` with `woff2_compress` (`woff2` 1.0.3), without subsetting or instancing.

## Reproduction

```sh
# Run from the repository root. Each shasum -c fails if a file differs from the table above.
D=$(mktemp -d)
mkdir "$D/input"
for F in Inter-Variable JetBrainsMono-Variable; do
  git show "204d104:static/fonts/$F.ttf" > "$D/input/$F.ttf"
done
shasum -a 256 -c <<EOF
29160a80ff49ddcab2c97711247e08b1fab27a484a329ce8b813d820dc559031  $D/input/Inter-Variable.ttf
48715a42ec242c21e9f02692891e147d022299a52e48d5e413e1a942193ffeda  $D/input/JetBrainsMono-Variable.ttf
EOF
for F in Inter-Variable JetBrainsMono-Variable; do
  woff2_compress "$D/input/$F.ttf"
  cmp "$D/input/$F.woff2" "static/fonts/$F.woff2"
done
shasum -a 256 -c <<EOF
23bcaa58fa90cdc9f4a7e24a31fec6a8afaf4d6aa11cade65e8c76773d73fb43  static/fonts/Inter-Variable.woff2
11038e282dd7cb983dfc4e565017f37a91041c073c8929771fb6e64d27814396  static/fonts/JetBrainsMono-Variable.woff2
EOF
```

# Owner review window images

These three PNG files are embedded in the executable with `include_bytes!`
and drawn in the left band of the Owner review window. They are decoration
only: if one fails to load, the window shows its text without it, and the
review works the same.

## Source and rights

The author made the originals with ChatGPT image generation and holds the
rights to use them. The originals are not in this repository. Each file below
was built from one original with `tools/review-window-assets.ps1` (Windows PowerShell 5.1, default
parameters: width 360, alpha low 112, alpha high 224).

| File | Use |
| --- | --- |
| `sora-waiting.png` | Waiting for an answer |
| `sora-paused.png` | Review paused |
| `sora-hurry.png` | 10 seconds or less left |

## Embedded files

| File | Size (px) | Bytes | SHA-256 |
| --- | --- | ---: | --- |
| `sora-waiting.png` | 360×354 | 271792 | `4f1f9fa2c3ec823211ad7fca7f2c5efd9731c950ff2af61208466c772af01742` |
| `sora-paused.png` | 360×331 | 249746 | `16ebe3df6e3779d691715b56b599393dc03ea545da27944b7bbefaa673ef39f8` |
| `sora-hurry.png` | 360×380 | 294371 | `b217798603c560cf207dbc3ba679ec6f52c5e5e3e89571c6ad887cdd67567e2a` |

Total 815909 bytes (budget: 1 MiB).

## What the build script changed

- `sora-waiting.png`: rows from 1170 down were cropped. They held a
  fragment of the triangle logo at the lower left.
- All three: alpha below 112 became 0 and alpha at or above 224 became 255,
  with a linear stretch between. This removes the faint white haze around
  the hair and the slight see-through of the body (the originals keep body
  alpha near 250). The image was then trimmed to its opaque area and scaled
  to 360 px wide on premultiplied pixels.

Not used: the full-body standing picture (its background glow is baked in),
the icon, and the mock-up sheet with its other faces (thumbs-up and others).

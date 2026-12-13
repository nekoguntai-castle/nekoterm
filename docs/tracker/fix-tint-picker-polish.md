# Window tint picker: swatch rows together, picker scrolled into view

- Branch: fix/tint-picker-polish
- State: in review
- PR: not opened yet

Seen on screen after PR 367: the two rows of swatches were spread down the full height of the gradient square, and opening the picker near the bottom of the page left it below the fold. The swatch rows now pack at the top (`content_start`), and opening the picker scrolls the page so all of it shows (the same `ensure_visible` canvas the search uses).

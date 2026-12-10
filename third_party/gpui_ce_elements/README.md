# gpui_ce_elements (patched)

A copy of `crates/gpui_elements` from [gpui-ce](https://github.com/gpui-ce/gpui-ce) at rev
`f388375d03e63d75811fa1cca3a563203b920d98` (Apache-2.0, see `LICENSE.md`), adapted to build
against official [GPUI](https://github.com/zed-industries/gpui) because official GPUI does not
ship a `gpui_elements` crate.

## Local changes

`EditableTextState::bounds_for_range` (`src/editable_text/state.rs`) returned `None` while the
text layout was older than the text. That happens right after an IME inserts marked text and
asks where the composition is, before the next frame lays the text out again. macOS then puts
the candidate window at the bottom-left corner of the screen.

The patched version falls back to the previous layout: the composition starts where the
caret already was, so positions before the edit are still right.

`EditableTextState::selected_range` is a public accessor for the selection as a byte range.
The app reads the caret when the text changes, where no window is at hand (`@` completion
works at the caret, not only at the end of the text).

`EditableTextElement` checks the current layout cache on each measurement. The layout engine
can measure the field at several widths in one frame. A cache hit must match the document
currently stored for painting so that redraws keep the same wrapping at the same width.

If official GPUI gains a built-in editable text element in the future, check whether it
covers these behaviors before removing this directory.

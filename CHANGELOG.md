# Changelog

A new version is published automatically on GitHub when the `version` in `Cargo.toml` changes on the `main` branch. The release notes are taken from the matching section below.

MRI Viewer is an informational and educational image viewer, not a medical device. It is not intended for diagnosis, and its measurements are approximate.

## 0.3.1

**Interface**

- On macOS, system windows (saving, choosing a file or folder) and the items macOS adds to the menu are now in the program's language instead of always English. This also works when the language chosen in the settings differs from the system's. After changing it, restart the program.
- On Windows, the same windows follow the language chosen in the settings if its language pack is installed; otherwise they stay in the system language.
- The program's name in Finder and the Dock follows the system language instead of always being Polish.

## 0.3.0

**New**

- Anonymous DICOM copy: **File → Export → Export Anonymous DICOM Copy…**, `mri-viewer anonymize FOLDER NEW_FOLDER`, or the MCP tool `export_anonymized`. Only technical fields from an allowlist are copied, identifiers are replaced, dates are shifted by one random number of days, and series that may have patient data in the image are skipped.
- MCP `map_point` finds the same place in other series of the same session.
- MCP `view_montage` accepts an exact list of slices (`slices`) and a crop (`region`).
- MCP `region_stats` takes several regions at once, rectangles or ellipses, and adds the median and the ratio to the first region. Its arguments changed: regions are now passed in `regions`.

**Fewer mistakes**

- MCP images say which side of the body each edge shows, taken from the file, and on which side of the middle slice the slice lies. This matters most for sagittal images.
- MCP images come with the formula for converting PNG positions to the original pixels used for measuring.
- Reconstructions of series with missing slices keep the correct proportions, leave the missing places blank and show a warning. The slice gap is no longer averaged over the hole.

**Privacy and safety**

- While patient data is hidden, `dicom_tags` shows only fields from an allowlist. Serial numbers, protocol names, comments, descriptions of the study and unique identifiers are now hidden, and the patient's name and ID are removed from series descriptions.
- `region_stats` no longer reads series that are hidden because of possible burned-in data.
- Exporting DICOM tags to a text file follows “Hide personal data in saved and copied views”, which is on by default.
- `save_path` never overwrites an existing file.
- Damaged files that declare an absurd number of frames are skipped instead of exhausting memory.
- Updated libraries, including fixes for three serde_json advisories.

**Claude (MCP)**

- Shorter answers: `list_series` can filter by study and plane and only lists the ids of localizers, and `series_details` gives the slice range unless `all_positions` is set.
- The server answers at once and scans the folder in the background.
- Clear messages when a folder does not exist or cannot be read. The scanner's own image number is shown next to the slice number.

## 0.2.1

**Claude (MCP)**

- `view_slice`, `view_montage` and `view_reformat` can save the rendered PNG to a file (`save_path`, absolute or starting with `~/`). With `return_image: false` the image is only saved and not sent back, which makes exporting many images cheap. No separate script is needed any more.

## 0.2.0

First public release.

**Viewing**

- Open a folder copied from an imaging CD (no DICOMDIR needed) and browse studies and series with thumbnails. JPEG, RLE and JPEG 2000 compressed images are supported.
- 1, 2 or 4 views side by side, with linked scrolling, reference lines and a 3D cursor (only between series in the same frame of reference).
- Reconstruction in other planes (MPR), brightness/contrast presets, negative, rotation and flips, and playback (loop or back and forth).
- Multi-echo, diffusion and dynamic series are split into separate stacks.

**Measurements**

- Distance and arrow notes, which you can select, move, edit and delete, with undo and redo.
- PRO mode adds angles, elliptical and rectangular ROIs with statistics, a pixel probe, manual window/level, colour maps, CT presets, a DICOM tag panel and a histogram.

**Interface**

- Native macOS menu, and the same menu inside the window on Windows and Linux.
- Settings for theme, interface and text size, font, colours, overlays, mouse wheel, playback and export.
- The interface is in English, French, German, Italian, Polish, Portuguese, Spanish and Ukrainian. It starts in the system language and can be changed in the settings.
- The toolbar always fits on one line and folds tools into menus in narrow windows.
- On Macs with two graphics cards, the app uses the integrated one.

**Export**

- Current image (PNG/JPEG), view with labels and measurements, copy to clipboard, whole series, GIF animation, thumbnail montage and DICOM tags as text.

**Claude (MCP)**

- Built-in MCP server (`mri-viewer mcp FOLDER`) with tools to list series, view slices, montages and reconstructions, measure distances, compute region statistics and read DICOM tags.
- **Help → Connect to Claude** adds the server to Claude Desktop or shows the command for Claude Code.

**Privacy**

- By default the patient's name, ID, date of birth, institution and physicians are hidden from Claude, together with folder paths and series that may have patient data burned into the pixels. `--show-patient` turns this off.
- Saved and copied views leave out the patient's name by default.

**License**

- MIT or Apache-2.0, at your option. Third-party licenses are in `THIRD_PARTY_LICENSES.md`, which is included in every package.

## 0.1.0

First test version (not published as a release): a simple viewer with an MCP server.

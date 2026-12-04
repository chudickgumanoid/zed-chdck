# chdck document & media previews

This fork adds built-in read-only previews to Zed for:

- **Documents**: `.pdf`, `.docx`, `.doc`, `.odt`, `.rtf`, `.pptx`, `.ppt`, `.odp`
- **Spreadsheets**: `.xlsx`, `.xls`, `.xlsm`, `.xlsb`, `.ods` (instant native multi-sheet table view with click-to-copy cells, plus optional LibreOffice PDF print layout toggle)
- **Media files**: `.mp4`, `.webm`, `.mov`, `.mkv`, `.avi`, `.wmv`, `.m4v`, `.mp3`, `.wav`, `.ogg`, `.flac`, `.m4a`, `.aac`, `.opus` (metadata card, optional `ffmpeg` video poster thumbnail, and one-click Open in Default Player / Reveal in Explorer)
- **Git Changes preview**: Selecting an existing image, document, spreadsheet, or media file in Git Changes opens its native preview instead of an empty text diff (single click reuses a preview tab; secondary confirm pins a tab). Text files and deleted files retain their existing diff behavior.
- **Native clipboard image paste**: Pressing `Ctrl+V` (or right-click → **Paste**) in the Project Panel when the system clipboard contains a screenshot or copied image saves it directly into the selected folder as `image-YYYYMMDD-HHMMSS.png` (preserving PNG/JPEG/GIF/WebP/SVG, or converting raw Windows BMP/DIB to lossless PNG). Works on both local and WSL/remote projects with zero background helper services.

## Rendering & Safety

- **PDF** pages render locally via Pdfium in a continuous vertical scroll view with crisp dynamic zoom (`Ctrl+Wheel`, `Ctrl+=`/`-`/`0`, or toolbar buttons) and chunked pagination for very large PDFs.
- **Spreadsheets** open natively in pure Rust (`calamine`) without modifying the source file, with sheet tabs, column/row headers, click-to-copy cell values, and a one-click switch to LibreOffice PDF layout.
- **Word / PowerPoint / OpenDocument** files are copied into a temporary directory and converted to PDF via headless LibreOffice with an isolated profile and macros disabled. Source files are never modified.
- Local projects and Windows-to-WSL projects are supported.

## Windows build

Install the prerequisites from `docs/src/development/windows.md` (Rust, Visual Studio C++ Build Tools, Windows SDK, CMake) and LibreOffice for Office-to-PDF conversion.

```powershell
$env:CARGO_PROFILE_RELEASE_FAST_DEBUG = "false"
cargo build --profile release-fast -p zed
./script/setup-chdck-preview.ps1
./script/run-chdck.ps1
```

## Existing settings and extensions

`run-chdck.ps1` imports `%APPDATA%\Zed` and `%LOCALAPPDATA%\Zed\extensions` into `%LOCALAPPDATA%\ZedChdck` on its first run. Subsequent runs use that isolated profile without touching your existing Zed installation or settings, and disable upstream auto-updates so your custom build is never overwritten.

## Verification

```powershell
cargo check -p project -p image_viewer -p git_ui
cargo test -p git_ui test_open_untracked_image_preview_from_changes
cargo test -p image_viewer document_viewer::tests
# With Pdfium configured and LibreOffice installed:
cargo test -p image_viewer document_viewer::tests -- --ignored
```

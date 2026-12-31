# Recall

A clipboard history manager for macOS, built with Tauri 2.

## Features

- **Clipboard Monitoring**: Automatically detects and saves clipboard changes (polling every 500ms)
- **Background App**: Keeps running after you close the window, with an icon in the Dock and none in the menu bar
- **Quick Access**: Double-tap the Option key to instantly open the history window
- **Search**: Filter clipboard history with real-time search
- **Theme Support**: System, Light, and Dark themes
- **Persistent Storage**: History saved in JSONL format (max 100 entries)
- **Duplicate Removal**: Automatically removes duplicates, keeping the most recent

## Installation

### Homebrew (recommended)
- https://github.com/naofumi-fujii/homebrew-recall

```bash
brew tap naofumi-fujii/recall
brew install --cask recall
```

### Build from Source

Prerequisites:
- Node.js
- Rust

```bash
npm install
npm run tauri build
```

The app bundle is created at `src-tauri/target/release/bundle/macos/Recall.app`.

## Usage

1. Launch Recall - its icon appears in the Dock, and it starts recording without opening a window
2. Copy text as usual - it's automatically saved to history
3. Double-tap the **Option** key, or click the Dock icon, to open the history window
4. Click any entry to copy it back to clipboard (window closes automatically)
5. Use the search box to filter entries
6. Click the trash button in the history window to clear the history (pinned entries are kept)
7. To quit, right-click the Dock icon and choose **Quit**, or press **Cmd+Q** while the window is open

To start Recall at login, add it in **System Settings > General > Login Items**.

## Development

```bash
npm install
npm run tauri dev
```

The app icon is drawn in `src-tauri/icons/icon.svg`. After editing it, regenerate the other files in that directory:

```bash
npm run tauri icon src-tauri/icons/icon.svg
```

## Data Storage

History location: `~/Library/Application Support/recall/clipboard_history.jsonl`

## Release

### Using GitHub Actions (Recommended)

1. Go to [Actions](https://github.com/naofumi-fujii/recall/actions/workflows/release.yml) tab
2. Click "Run workflow"
3. Select the version bump type (patch/minor/major)
4. Click "Run workflow"

The workflow will automatically update versions, create a tag, build universal binaries (x86_64 + arm64), and publish the release.

## License

MIT

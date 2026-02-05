#!/bin/sh
set -e

# Build all targets and generate static site into target/site/
# Requires: cargo-zigbuild, zig, rustup targets
#
# Usage: ./scripts/release.sh <BASE_URL>
# Example: ./scripts/release.sh https://matthewperiut.github.io/babric2ornithe
#
# Setup (one-time):
#   cargo install cargo-zigbuild
#   sudo pacman -S zig                    # or: brew install zig / apt install zig
#   rustup target add x86_64-apple-darwin aarch64-apple-darwin \
#     x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu \
#     x86_64-pc-windows-gnu aarch64-pc-windows-gnu

if [ -z "$1" ]; then
    echo "Usage: ./scripts/release.sh <BASE_URL>"
    echo "Example: ./scripts/release.sh https://matthewperiut.github.io/babric2ornithe"
    exit 1
fi

BASE_URL="$1"
VERSION=$(grep '^version' Cargo.toml | head -1 | sed 's/.*"\(.*\)".*/\1/')
SITE_DIR="target/site"

echo "=== babric2ornithe release v${VERSION} ==="
echo "Base URL: ${BASE_URL}"

# Ensure ~/.cargo/bin is in PATH
export PATH="$HOME/.cargo/bin:$PATH"

# Check prerequisites
if ! command -v cargo-zigbuild >/dev/null 2>&1; then
    echo "Error: cargo-zigbuild not found. Install with: cargo install cargo-zigbuild"
    exit 1
fi
if ! zig version >/dev/null 2>&1; then
    echo "Error: zig not found. Install with your package manager (pacman -S zig / brew install zig)"
    exit 1
fi

# Targets: rust-target -> friendly-name
TARGETS="
x86_64-apple-darwin:darwin-x86_64
aarch64-apple-darwin:darwin-arm64
x86_64-unknown-linux-gnu:linux-x86_64
aarch64-unknown-linux-gnu:linux-arm64
x86_64-pc-windows-gnu:windows-x86_64
aarch64-pc-windows-gnu:windows-arm64
"

mkdir -p "${SITE_DIR}/bin"

# Build each target
BUILT=0
FAILED=0
for entry in $TARGETS; do
    TARGET=$(echo "$entry" | cut -d: -f1)
    NAME=$(echo "$entry" | cut -d: -f2)

    EXT=""
    case "$NAME" in
        windows-*) EXT=".exe" ;;
    esac

    BINARY="babric2ornithe-${NAME}${EXT}"
    echo ""
    echo "--- Building ${BINARY} (${TARGET}) ---"

    # Add target if missing
    rustup target add "$TARGET" 2>/dev/null || true

    if cargo zigbuild --release --target "$TARGET" 2>&1; then
        cp "target/${TARGET}/release/babric2ornithe${EXT}" "${SITE_DIR}/bin/${BINARY}"
        echo "  -> ${SITE_DIR}/bin/${BINARY}"
        BUILT=$((BUILT + 1))
    else
        echo "  SKIP: build failed for ${TARGET}"
        FAILED=$((FAILED + 1))
    fi
done

echo ""
echo "Built ${BUILT}/6 targets (${FAILED} failed)"
echo ""
echo "--- Generating site ---"

# Generate install.sh
cat > "${SITE_DIR}/install.sh" << 'SCRIPT_EOF'
#!/bin/sh
set -e

VERSION="__VERSION__"
BASE_URL="__BASE_URL__"

echo "Installing babric2ornithe v${VERSION}..."

OS="$(uname -s)"
case "$OS" in
    Linux*)  OS="linux" ;;
    Darwin*) OS="darwin" ;;
    *)
        echo "Error: Unsupported OS: $OS"
        echo "babric2ornithe is available for Linux and macOS."
        echo "For Windows, use PowerShell: irm __BASE_URL__/install.ps1 | iex"
        exit 1
        ;;
esac

ARCH="$(uname -m)"
case "$ARCH" in
    x86_64|amd64) ARCH="x86_64" ;;
    aarch64|arm64) ARCH="arm64" ;;
    *)
        echo "Error: Unsupported architecture: $ARCH"
        echo "babric2ornithe is available for x86_64 and arm64."
        exit 1
        ;;
esac

BINARY="babric2ornithe-${OS}-${ARCH}"
URL="${BASE_URL}/bin/${BINARY}"

INSTALL_DIR="${HOME}/.local/bin"
mkdir -p "$INSTALL_DIR"

echo "Downloading ${BINARY}..."
if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$URL" -o "${INSTALL_DIR}/babric2ornithe"
elif command -v wget >/dev/null 2>&1; then
    wget -qO "${INSTALL_DIR}/babric2ornithe" "$URL"
else
    echo "Error: curl or wget is required"
    exit 1
fi

chmod +x "${INSTALL_DIR}/babric2ornithe"

# Save source URL for remote manifest lookups
CONFIG_DIR="${HOME}/.config/babric2ornithe"
mkdir -p "$CONFIG_DIR"
echo "${BASE_URL}" > "${CONFIG_DIR}/source_url"

echo "Installed babric2ornithe v${VERSION} to ${INSTALL_DIR}/babric2ornithe"

case ":$PATH:" in
    *":${INSTALL_DIR}:"*) ;;
    *)
        echo ""
        echo "Warning: ${INSTALL_DIR} is not in your PATH. Add it with:"
        echo "  export PATH=\"\$HOME/.local/bin:\$PATH\""
        ;;
esac

echo ""
echo "Run 'babric2ornithe --help' to get started."
SCRIPT_EOF

sed -i "s|__VERSION__|${VERSION}|g" "${SITE_DIR}/install.sh"
sed -i "s|__BASE_URL__|${BASE_URL}|g" "${SITE_DIR}/install.sh"

# Generate install.ps1
cat > "${SITE_DIR}/install.ps1" << 'SCRIPT_EOF'
$ErrorActionPreference = "Stop"

$Version = "__VERSION__"
$BaseUrl = "__BASE_URL__"

Write-Host "Installing babric2ornithe v$Version..."

$Arch = switch ([System.Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture) {
    "X64"  { "x86_64" }
    "Arm64" { "arm64" }
    default {
        Write-Error "Unsupported architecture: $_. babric2ornithe is available for x86_64 and arm64."
        exit 1
    }
}

$Binary = "babric2ornithe-windows-${Arch}.exe"
$Url = "${BaseUrl}/bin/${Binary}"

$InstallDir = "$env:LOCALAPPDATA\babric2ornithe"
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null

$DestPath = Join-Path $InstallDir "babric2ornithe.exe"

Write-Host "Downloading ${Binary}..."
Invoke-WebRequest -Uri $Url -OutFile $DestPath -UseBasicParsing

# Save source URL for remote manifest lookups
$ConfigDir = "$env:LOCALAPPDATA\babric2ornithe"
[System.IO.File]::WriteAllText((Join-Path $ConfigDir "source_url"), $BaseUrl)

$UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
if ($UserPath -notlike "*$InstallDir*") {
    [Environment]::SetEnvironmentVariable("Path", "$UserPath;$InstallDir", "User")
    Write-Host ""
    Write-Host "Added $InstallDir to your PATH. Restart your terminal for this to take effect."
}

Write-Host ""
Write-Host "Installed babric2ornithe v$Version to $DestPath"
Write-Host "Run 'babric2ornithe --help' to get started."
SCRIPT_EOF

sed -i "s|__VERSION__|${VERSION}|g" "${SITE_DIR}/install.ps1"
sed -i "s|__BASE_URL__|${BASE_URL}|g" "${SITE_DIR}/install.ps1"

# Generate index.html
cat > "${SITE_DIR}/index.html" << HTML_EOF
<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>babric2ornithe v${VERSION}</title>
    <style>
        * { margin: 0; padding: 0; box-sizing: border-box; }
        body {
            font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, monospace;
            background: #0d1117;
            color: #e6edf3;
            min-height: 100vh;
            display: flex;
            flex-direction: column;
            align-items: center;
            justify-content: center;
            padding: 2rem;
        }
        h1 { font-size: 2.5rem; margin-bottom: 0.5rem; }
        .version {
            font-size: 1rem;
            color: #7ee787;
            margin-bottom: 2rem;
            font-weight: normal;
        }
        .desc {
            color: #8b949e;
            margin-bottom: 2.5rem;
            text-align: center;
            max-width: 500px;
            line-height: 1.6;
        }
        .install-section { margin-bottom: 2rem; width: 100%; max-width: 620px; }
        .install-section h2 {
            font-size: 0.85rem;
            text-transform: uppercase;
            letter-spacing: 0.1em;
            color: #8b949e;
            margin-bottom: 0.5rem;
        }
        .cmd-box {
            background: #161b22;
            border: 1px solid #30363d;
            border-radius: 8px;
            padding: 1rem 1.25rem;
            font-family: "SF Mono", "Fira Code", monospace;
            font-size: 0.9rem;
            position: relative;
            cursor: pointer;
            transition: border-color 0.2s;
            overflow-x: auto;
            white-space: nowrap;
        }
        .cmd-box:hover { border-color: #58a6ff; }
        .cmd-box::after {
            content: "click to copy";
            position: absolute;
            right: 1rem;
            top: 50%;
            transform: translateY(-50%);
            font-size: 0.7rem;
            color: #484f58;
            pointer-events: none;
        }
        .cmd-box.copied::after { content: "copied!"; color: #7ee787; }
        .platforms {
            margin-top: 2.5rem;
            text-align: center;
            color: #484f58;
            font-size: 0.8rem;
        }
        .platforms span { margin: 0 0.5rem; }
    </style>
</head>
<body>
    <h1>babric2ornithe</h1>
    <p class="version">v${VERSION}</p>
    <p class="desc">Migrate Babric-based Minecraft mod projects to Ornithe. Handles mapping migration, build.gradle transformation, dependency management, and more.</p>

    <div class="install-section">
        <h2>macOS / Linux</h2>
        <div class="cmd-box" onclick="copyCmd(this)">curl -fsSL ${BASE_URL}/install.sh | sh</div>
    </div>

    <div class="install-section">
        <h2>Windows (PowerShell)</h2>
        <div class="cmd-box" onclick="copyCmd(this)">irm ${BASE_URL}/install.ps1 | iex</div>
    </div>

    <div class="platforms">
        <span>macOS x86_64</span>
        <span>macOS arm64</span>
        <span>Linux x86_64</span>
        <span>Linux arm64</span>
        <span>Windows x86_64</span>
        <span>Windows arm64</span>
    </div>

    <script>
        function copyCmd(el) {
            navigator.clipboard.writeText(el.textContent.replace("click to copy", "").trim());
            el.classList.add("copied");
            setTimeout(() => el.classList.remove("copied"), 1500);
        }
    </script>
</body>
</html>
HTML_EOF

echo ""
echo "=== Site generated at ${SITE_DIR}/ ==="
ls -la "${SITE_DIR}/"
echo ""
echo "Binaries:"
ls -la "${SITE_DIR}/bin/" 2>/dev/null || echo "  (none built yet)"
echo ""
echo "To serve locally: cd ${SITE_DIR} && python3 -m http.server 8000"

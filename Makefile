.PHONY: test rust-release macos app linux clean

ROOT := $(CURDIR)
APP_BUNDLE := $(ROOT)/dist/Basejump.app

test:
	cargo test --workspace

rust-release:
	MACOSX_DEPLOYMENT_TARGET=14.0 cargo build --release -p basejump-ffi

macos: rust-release
	cd macos && swift build -c release \
		-Xlinker -L$(ROOT)/target/release \
		-Xlinker -lbasejump_ffi
	@echo "Built macOS binary: macos/.build/release/basejump"

-include Makefile.local

BUNDLE_ID ?= com.basejump.app
SIGN_IDENTITY ?= $(shell security find-identity -p codesigning 2>/dev/null | awk -F'"' '/"Basejump Local Dev"/{print $$2; exit}')
ifeq ($(SIGN_IDENTITY),)
SIGN_IDENTITY := $(shell security find-identity -v -p codesigning 2>/dev/null | awk -F'"' '/Apple Development/{print $$2; exit}')
endif

app: macos
	rm -rf $(APP_BUNDLE)
	mkdir -p $(APP_BUNDLE)/Contents/MacOS
	cp macos/.build/release/basejump $(APP_BUNDLE)/Contents/MacOS/basejump
	@printf '<?xml version="1.0" encoding="UTF-8"?>\n\
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">\n\
<plist version="1.0">\n\
<dict>\n\
	<key>CFBundleExecutable</key><string>basejump</string>\n\
	<key>CFBundleIdentifier</key><string>$(BUNDLE_ID)</string>\n\
	<key>CFBundleName</key><string>Basejump</string>\n\
	<key>CFBundlePackageType</key><string>APPL</string>\n\
	<key>CFBundleShortVersionString</key><string>0.1.0</string>\n\
	<key>LSUIElement</key><true/>\n\
	<key>NSScreenCaptureUsageDescription</key><string>Basejump captures the screen to see and operate your desktop via your configured model endpoint.</string>\n\
	<key>NSMicrophoneUsageDescription</key><string>Basejump listens for hands-free voice commands and sends audio only to your configured STT endpoint.</string>\n\
</dict>\n\
</plist>\n' > $(APP_BUNDLE)/Contents/Info.plist
	@if [ -n "$(SIGN_IDENTITY)" ]; then \
		echo "Signing with identity: $(SIGN_IDENTITY)"; \
		codesign --force --deep --sign "$(SIGN_IDENTITY)" $(APP_BUNDLE); \
	else \
		echo "Note: no local codesigning certificate found; using ad-hoc signing (see README.md to create a persistent local cert so rebuilds keep macOS permissions)"; \
		codesign --force --deep --sign - $(APP_BUNDLE); \
	fi
	@echo "Built app bundle: $(APP_BUNDLE)"

linux:
	cargo build --release -p basejump-linux
	@echo "Built Linux binary: target/release/basejump"

clean:
	cargo clean
	rm -rf macos/.build dist

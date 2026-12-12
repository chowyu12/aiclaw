# AIClaw 桌面应用：统一入口。
#
# 日常只要记两个：
#   make dev     起整个应用，手动测功能
#   make check   检查 Rust 内核和桌面应用
#
# 其余 target 是这两个的组成部分，单独跑用来定位问题。
# 构建规则由 Cargo 和各工作区的 package.json 管理。

SHELL := /bin/bash
.DEFAULT_GOAL := help

ROOT      := $(shell pwd)
DESKTOP   := $(ROOT)/apps/desktop
AGENT_DIR := $(ROOT)/tools/claw-agent
AGENT_BIN := $(AGENT_DIR)/claw-agent
STAMP     := $(ROOT)/node_modules/.make-install-stamp
# Follow the toolchain selected by go.mod, including automatic toolchain downloads.
GOFMT     = $(shell go env GOROOT)/bin/gofmt

# 渲染层热更用的端口。strictPort 保证要么就是它，要么直接失败——
# 端口被占时静默换一个，Electron 那边还连着旧地址，会很难查。
VITE_PORT ?= 5173

# 内核是根模块的一部分：它 import 了 internal/ 下的插件系统与存储层，
# 所以这几处任何一个 .go 变了都要重编。
GO_SOURCES := $(shell find $(AGENT_DIR) $(ROOT)/internal $(ROOT)/pkg -name '*.go' -not -name '*_test.go' 2>/dev/null)
BUNDLED_PLUGINS := $(wildcard assets/bundled-plugins/*.go assets/bundled-plugins/*/plugin.json)

.PHONY: help deps deps-electron build build-go build-app-server build-client build-desktop build-desktop-electron dev dev-ui dev-electron \
        test test-rust test-go test-renderer smoke smoke-go smoke-desktop scenarios smoke-browser icon \
        package package-mac package-mac-intel package-win package-linux install-mac \
        typecheck fmt fmt-check vet nocgo check check-electron doctor clean distclean build-computer test-computer-native

help: ## 列出可用 target
	@echo "AIClaw —— 可用命令："
	@echo
	@grep -hE '^[a-zA-Z_-]+:.*?## .*$$' $(MAKEFILE_LIST) \
		| awk 'BEGIN {FS = ":.*?## "}; {printf "  \033[36m%-18s\033[0m %s\n", $$1, $$2}'
	@echo
	@echo "第一次跑：make dev"

# ---------- 依赖 ----------

deps: $(STAMP) ## 安装 npm 依赖（已装则跳过）

# 用戳文件而不是 node_modules 目录本身：目录的 mtime 会被任何一次
# 安装子包改掉，拿它当依据会反复重装。
$(STAMP): package.json package-lock.json
	npm ci --ignore-scripts --no-audit --no-fund
	@mkdir -p $(dir $(STAMP)) && touch $(STAMP)

deps-electron: deps ## 为旧版对照命令下载 Electron
	npm run setup:electron

# ---------- 构建 ----------

build: build-desktop ## 构建本平台的 Tauri 桌面应用和安装包

build-client: deps ## 编译 agent-client（TS）
	npm run build -w @aiclaw/agent-client

build-go: $(AGENT_BIN) ## 编译 claw-agent

build-app-server: ## 编译 Rust JSON-RPC 服务
	cargo build --locked --manifest-path tools/claw-agent-rs/Cargo.toml --bin aiclaw-app-server

.PHONY: build-cli
CLI_VERSION = $(shell node -p "(process.env.GITHUB_REF_NAME || '').match(/^v([0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.-]+)?)$$/)?.[1] || require('./package.json').version")
CLI_EXE = aiclaw$(shell node -p "process.platform === 'win32' ? '.exe' : ''")
build-cli: ## 构建可独立运行的 Rust AIClaw CLI
	AICLAW_VERSION='$(CLI_VERSION)' cargo build --locked --release --manifest-path tools/claw-agent-rs/Cargo.toml --bin aiclaw
	mkdir -p build/cli
	cp "$${CARGO_TARGET_DIR:-tools/claw-agent-rs/target}/release/$(CLI_EXE)" "build/cli/$(CLI_EXE)"

# CGO_ENABLED=0 是硬要求，不是优化：开了 cgo 就没法交叉编译（一台 Linux 上
# 出四个平台的包），还要求每台构建机装好 C 工具链。两个 SQLite 库都是纯 Go
# 实现，正是为此选的。make nocgo 守着这条。
# Tool schemas are embedded into the Go binary; changing only JSON must rebuild
# the legacy kernel too, so its desktop comparison uses the current tool contract.
$(AGENT_BIN): $(GO_SOURCES) $(BUNDLED_PLUGINS) go.mod $(AGENT_DIR)/internal/agent/computer-tools.json
	CGO_ENABLED=0 go build -o $(AGENT_BIN) ./tools/claw-agent

test-computer-native: ## Verify Cua background policy, MCP leases and cancellation
	npm run test:computer-native

build-computer: ## Stage the pinned official Cua Driver
	node scripts/stage-computer-runtime.mjs

build-desktop: deps ## 构建 Tauri 桌面应用
	npm run build -w @aiclaw/desktop

build-desktop-electron: deps-electron build-client build-computer ## 编译旧版 Electron 应用以作迁移对照
	npm run build:electron -w @aiclaw/desktop

# ---------- 起应用 ----------

dev: deps ## 启动 Tauri 桌面应用，支持 Vue 热更新
	npm run dev -w @aiclaw/desktop

dev-ui: dev ## 启动桌面应用并启用热更新

dev-electron: deps-electron build-go build-client build-computer ## 启动旧版 Electron 应用以作迁移对照
	@cd $(DESKTOP) && npm run build:main && npm run build:preload
	@set -e; \
	cd $(DESKTOP); \
	npx --no-install vite --port $(VITE_PORT) --strictPort & \
	VITE_PID=$$!; \
	trap 'kill $$VITE_PID 2>/dev/null || true' EXIT INT TERM; \
	for i in $$(seq 1 100); do \
		curl -sf http://localhost:$(VITE_PORT) >/dev/null && break; \
		sleep 0.2; \
	done; \
	VITE_DEV_SERVER_URL=http://localhost:$(VITE_PORT) node ../../scripts/launch-desktop.mjs

# ---------- 验证 ----------

check: deps typecheck test ## 检查 Rust 内核和桌面应用

check-electron: fmt-check vet nocgo test-go test-renderer typecheck test-computer-native smoke-go smoke-desktop ## 旧版 Electron 迁移对照
	@echo
	@echo "全部通过。"

test: test-rust ## 运行当前内核和桌面宿主测试

test-rust: ## Rust 内核与 Tauri 宿主测试
	cargo test --locked --manifest-path tools/claw-agent-rs/Cargo.toml --lib --tests
	cargo test --locked --manifest-path apps/desktop/src-tauri/Cargo.toml

test-go: ## Go 单元与集成测试（内核 + 插件系统 + 存储层）
	go test -race -count=1 ./...

# 这组用例里一大半是安全用例，别只当成格式测试：
#   - Markdown 渲染器的输入是模型输出，而模型输出会被它读到的文件和命令结果影响；
#   - computer use 的窗口身份、快照与错误回传是桌面操作的边界。
test-renderer: ## 纯函数测试（Markdown 渲染与转义、配置归一化、版本比较……）
	npm run test:renderer
	npm run test:updater

smoke: build-app-server build-client ## 用本地模型夹具验证 Rust 桌面与移动 Code Mode
	npm run smoke

smoke-go: build-go build-client ## 旧版 Go 内核的协议对照
	npm run smoke:go

# 发布前跑，不进 check：它真打模型（十几次调用，画图朗读各一次），花钱也慢。
# 用桌面应用「配置」页里的默认模型与多模态角色；凭据从 ~/.aiclaw/aiclaw.db 拷一份出来用，
# 不碰原库。产物（会话、生成的图与音频）在 build/scenarios/<时间>/。
scenarios: build-app-server build-client ## 发布前场景测试：真打模型，对话 / 文件 / 命令 / 审批 / 看图 / 画图 / 朗读 / 听写 / 搜索 / 并发
	npm run scenarios

# 这条要起 Electron，需要图形会话（Linux CI 上套 xvfb-run）。
# 没有图形会话的环境用 SKIP_DESKTOP_SMOKE=1 跳过——但那样就漏掉了
# preload、IPC 桥接、界面起不起得来这一整段，本机务必跑。
smoke-desktop: deps build-desktop-electron ## 旧版桌面宿主冒烟：preload 注入、IPC 桥接、页面渲染、应用图标
ifdef SKIP_DESKTOP_SMOKE
	@echo "跳过桌面冒烟（SKIP_DESKTOP_SMOKE 已设）——preload 与界面这段没有验。"
else
	npm run smoke:desktop
endif

smoke-browser: deps build-desktop-electron ## 旧版浏览器扩展端到端测试（需图形会话）
	./scripts/e2e-browser-extension.sh

icon: deps-electron ## 从品牌标识重新生成应用图标（产物要提交）
	npx electron scripts/make-icon.cjs

typecheck: build-client ## 检查各端的 TypeScript 类型
	npm run typecheck

fmt: ## 格式化 Go 代码
	"$(GOFMT)" -w $(AGENT_DIR) $(ROOT)/internal $(ROOT)/pkg

fmt-check: ## 检查 Go 格式与安装脚本语法（CI 用，不改文件）
	@unformatted=$$("$(GOFMT)" -l $(AGENT_DIR) $(ROOT)/internal $(ROOT)/pkg); \
	if [ -n "$$unformatted" ]; then \
		echo "以下文件未格式化，跑 make fmt："; echo "$$unformatted"; exit 1; \
	fi
	@bash -n scripts/install-mac.sh

vet: ## go vet
	go vet ./...

# 交叉编译到 Windows 是最直接的 cgo 探针：只要有哪个依赖需要 cgo，这里就断。
# 本机 CGO_ENABLED=0 能过不代表没问题——cgo 的依赖在本机有 C 工具链时照样能编。
nocgo: ## 确认内核不依赖 cgo（交叉编译到 Windows 验证）
	@CGO_ENABLED=0 GOOS=windows GOARCH=amd64 go build -o /dev/null ./tools/claw-agent
	@echo "内核不需要 cgo。"

doctor: ## 检查本机环境与构建产物
	@echo "rustc     : $$(rustc --version 2>/dev/null || echo '未安装')"
	@echo "cargo     : $$(cargo --version 2>/dev/null || echo '未安装')"
	@echo "node      : $$(node --version 2>/dev/null || echo '未安装')"
	@echo "npm       : $$(npm --version 2>/dev/null || echo '未安装')"
	@echo "依赖      : $$([ -d $(ROOT)/node_modules ] && echo 已安装 || echo '未安装，跑 make deps')"
	@echo "AIClaw CLI: $$([ -x build/cli/$(CLI_EXE) ] && echo build/cli/$(CLI_EXE) || echo '未编译，跑 make build-cli')"

# ---------- 打包 ----------
#
package-mac: deps ## 在 macOS 上构建 Apple Silicon Tauri 应用和 DMG
	npm run build:tauri -w @aiclaw/desktop -- --target aarch64-apple-darwin --bundles app,dmg -- --locked

package-mac-intel: deps ## 在 macOS 上构建 Intel Tauri 应用和 DMG
	npm run build:tauri -w @aiclaw/desktop -- --target x86_64-apple-darwin --bundles app,dmg -- --locked

package-win: deps ## 在 Windows 上构建 x64 NSIS 安装包
	npm run package:win-installer

package-linux: deps ## 在 Linux 上构建 x64 DEB 与 AppImage
	npm run build:tauri -w @aiclaw/desktop -- --target x86_64-unknown-linux-gnu --bundles deb,appimage -- --locked

package: build ## 打本平台的 Tauri 安装包

TAURI_TARGET_DIR = $(abspath $(if $(CARGO_TARGET_DIR),$(CARGO_TARGET_DIR),apps/desktop/src-tauri/target))
install-mac: deps ## 在本机架构构建 Tauri 应用并安装到「应用程序」
	CARGO_TARGET_DIR="$(TAURI_TARGET_DIR)" npm run build:tauri -w @aiclaw/desktop -- --bundles app -- --locked
	./scripts/install-mac.sh "$(TAURI_TARGET_DIR)/release/bundle/macos/AIClaw.app"

# ---------- 清理 ----------

clean: ## 删构建产物，保留 node_modules
	rm -f $(AGENT_BIN) $(AGENT_BIN).exe
	rm -rf $(DESKTOP)/dist $(ROOT)/packages/agent-client/dist
	rm -rf $(ROOT)/build $(ROOT)/release $(ROOT)/dist-release

distclean: clean ## 连 node_modules 一起删
	rm -rf $(ROOT)/node_modules $(ROOT)/packages/*/node_modules $(ROOT)/apps/*/node_modules

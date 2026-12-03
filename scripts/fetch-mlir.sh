#!/usr/bin/env bash
# fetch-mlir.sh：检查本地 MLIR 是否可用，不可用则从 GitHub Release 下载。
#
# 用法：
#   ./scripts/fetch-mlir.sh          # 检查 + 下载（如需要）
#   ./scripts/fetch-mlir.sh --force  # 强制重新下载
#
# 前提：
#   - gh CLI 已登录（或设置 GITHUB_TOKEN）
#   - GitHub Release tag "mlir-deps" 存在（由 .github/workflows/mlir-release.yml
#     在 CI 上源码构建后自动发布；资产不在时手动触发该 workflow）

set -euo pipefail

MLIR_INSTALL_DIR="${MLIR_INSTALL_DIR:-tools/llvm/install}"
MLIR_RELEASE_TAG="mlir-deps"

# 检查本地是否已有 llvm-config
check_local() {
    if [ -x "${MLIR_INSTALL_DIR}/bin/llvm-config" ]; then
        local version
        version=$("${MLIR_INSTALL_DIR}/bin/llvm-config" --version 2>/dev/null || echo "unknown")
        echo "✅ 本地 MLIR 已就绪: ${MLIR_INSTALL_DIR}/bin/llvm-config (LLVM ${version})"
        return 0
    fi
    # 检查系统安装
    if command -v llvm-config &>/dev/null; then
        local version
        version=$(llvm-config --version 2>/dev/null || echo "unknown")
        echo "✅ 系统 MLIR 已就绪: $(which llvm-config) (LLVM ${version})"
        return 0
    fi
    return 1
}

# 从 GitHub Release 下载
download() {
    echo "📦 从 GitHub Release 下载 MLIR..."
    mkdir -p "${MLIR_INSTALL_DIR}"

    # 检查 gh CLI
    if ! command -v gh &>/dev/null; then
        echo "❌ 需要 gh CLI 或本地 MLIR。安装: https://cli.github.com/"
        echo "   或手动从 https://github.com/$(git remote get-url origin 2>/dev/null | sed 's/.*github.com[:/]//' | sed 's/\.git$//')/releases/tag/${MLIR_RELEASE_TAG} 下载"
        return 1
    fi

    # 下载
    local os_arch
    os_arch="$(uname -s)-$(uname -m | sed 's/x86_64/x86_64/')"
    local pattern="mlir-*-${os_arch,,}*"

    echo "   Release: ${MLIR_RELEASE_TAG}"
    echo "   Pattern: ${pattern}"

    if gh release download "${MLIR_RELEASE_TAG}" -p "${pattern}" -D "${MLIR_INSTALL_DIR}" --clobber 2>/dev/null; then
        # 解压
        local archive
        archive=$(find "${MLIR_INSTALL_DIR}" -name "mlir-*.tar.gz" -o -name "mlir-*.zip" | head -1)
        if [ -n "${archive}" ]; then
            echo "   解压: ${archive}"
            if [[ "${archive}" == *.tar.gz ]]; then
                tar -xzf "${archive}" -C "${MLIR_INSTALL_DIR}"
            elif [[ "${archive}" == *.zip ]]; then
                unzip -o "${archive}" -d "${MLIR_INSTALL_DIR}"
            fi
            echo "✅ MLIR 已下载到 ${MLIR_INSTALL_DIR}"
            echo ""
            echo "使用方法："
            echo "  export LLVM_CONFIG_PATH=${MLIR_INSTALL_DIR}/bin/llvm-config"
            echo "  cargo test -p pebble-mlir --features melior"
            return 0
        fi
    fi

    echo "❌ 下载失败。请检查："
    echo "   1. GitHub Release '${MLIR_RELEASE_TAG}' 是否存在"
    echo "   2. 是否已运行 .github/workflows/mlir-release.yml 创建预编译包"
    echo "   3. gh auth status 是否已登录"
    return 1
}

# 主逻辑
if check_local && [ "${1:-}" != "--force" ]; then
    exit 0
fi

echo "🔧 MLIR 未找到，开始获取..."
download

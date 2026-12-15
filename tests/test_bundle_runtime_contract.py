"""安装包与 Rust sidecar 打包产物契约。

M5 清理完成后，桌面端只打包两个运行时负载：
1. `src-tauri/tauri.conf.json` 的 `bundle.externalBin = ["binaries/workbuddy2api-core"]`
2. `src-tauri/tauri.conf.json` 的 `bundle.resources = {"../turing_helper.cjs": "turing_helper.cjs"}`（strict map 形态，防 `_up_` 路径漂移）

任何已退役的 Python 内核 / 内置 CPython 运行时（`converter.py`、`src-tauri/runtime/`、`prepare_bundle_runtime.py`）
都不许重新回到仓库、打包清单或工作流中。
"""

from __future__ import annotations

import json
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TAURI_CONF = ROOT / "src-tauri" / "tauri.conf.json"
BUILD_RS = ROOT / "src-tauri" / "build.rs"
GITIGNORE = ROOT / ".gitignore"
BINARIES_README = ROOT / "src-tauri" / "binaries" / "README.md"
BUILD_SIDECAR_MJS = ROOT / "scripts" / "build-sidecar.mjs"
RELEASE_YML = ROOT / ".github" / "workflows" / "release.yml"

LEGACY_PYTHON_MODULES = (
    "converter.py",
    "anthropic_compat.py",
    "anthropic_stream.py",
    "deepseek_thinking.py",
    "desensitize.py",
    "request_pacer.py",
    "responses_compat.py",
    "responses_projection.py",
    "token_refresher.py",
    "wb_atrest.py",
)


def _load_conf() -> dict:
    return json.loads(TAURI_CONF.read_text(encoding="utf-8"))


def test_legacy_python_runtime_and_modules_are_retired():
    assert not (ROOT / "src-tauri" / "runtime").exists(), "src-tauri/runtime 应已在 M5 删除"
    assert not (ROOT / "scripts" / "prepare_bundle_runtime.py").exists(), "prepare_bundle_runtime.py 应已删除"
    for mod in LEGACY_PYTHON_MODULES:
        assert not (ROOT / mod).exists(), f"遗留 Python 模块 {mod} 应已从仓库根目录删除"


def test_tauri_conf_bundles_sidecar_external_bin_and_turing_helper_map():
    conf = _load_conf()
    bundle = conf.get("bundle") or {}

    ext = bundle.get("externalBin")
    assert ext == ["binaries/workbuddy2api-core"], (
        f"bundle.externalBin 必须精确为 ['binaries/workbuddy2api-core']，当前: {ext!r}"
    )

    resources = bundle.get("resources")
    assert isinstance(resources, dict), f"bundle.resources 必须为 dict（防 _up_），当前: {type(resources).__name__}"
    assert resources == {"../turing_helper.cjs": "turing_helper.cjs"}, (
        f"bundle.resources 必须仅包含 turing_helper.cjs 映射，当前: {resources!r}"
    )
    for src, dest in resources.items():
        assert not dest.startswith(".."), f"bundle.resources 目标路径不得含 '..': {dest!r}"
        assert "runtime" not in src and not src.endswith(".py"), f"不得再打包 Python 运行时或脚本: {src!r}"
        resolved = (ROOT / "src-tauri" / src).resolve()
        assert resolved.is_file(), f"bundle.resources 源不存在: {resolved}"


def test_gitignore_ignores_sidecar_binaries_except_readme_and_drops_runtime():
    gi = GITIGNORE.read_text(encoding="utf-8")
    lines = [ln.strip() for ln in gi.splitlines() if ln.strip() and not ln.lstrip().startswith("#")]
    assert "src-tauri/binaries/*" in lines, ".gitignore 缺少 src-tauri/binaries/*"
    assert "!src-tauri/binaries/README.md" in lines, ".gitignore 缺少 !src-tauri/binaries/README.md"
    assert all("src-tauri/runtime" not in ln for ln in lines), ".gitignore 不应再保留已删除的 src-tauri/runtime 规则"


def test_build_rs_does_not_watch_removed_runtime_dir():
    src = BUILD_RS.read_text(encoding="utf-8")
    assert "tauri_build::build()" in src
    assert "../runtime" not in src, "src-tauri/build.rs 不应再监视已删除的 ../runtime"


def test_binaries_readme_and_build_sidecar_script_contracts():
    assert BINARIES_README.is_file(), "缺少 src-tauri/binaries/README.md"
    readme = BINARIES_README.read_text(encoding="utf-8")
    assert "workbuddy2api-core" in readme and "build-sidecar.mjs" in readme

    script = BUILD_SIDECAR_MJS.read_text(encoding="utf-8")
    assert "wb2a-sidecar" in script
    assert "workbuddy2api-core" in script
    assert "--locked" in script
    assert "CARGO_BUILD_TARGET" in script


def test_release_workflow_builds_sidecar_instead_of_python_runtime():
    wf = RELEASE_YML.read_text(encoding="utf-8")
    assert "build:sidecar" in wf or "build-sidecar.mjs" in wf, "release.yml 必须调用 build:sidecar / build-sidecar.mjs"
    assert "verify_build_artifact.py" in wf, "release.yml 必须调用 verify_build_artifact.py"
    assert "prepare_bundle_runtime.py" not in wf, "release.yml 不得再调用 prepare_bundle_runtime.py"

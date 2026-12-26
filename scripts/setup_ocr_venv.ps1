# Setup project-local GPU PaddleOCR (PP-OCRv6) virtual environment at .venv-ocr
# Designed to work reliably out-of-the-box in Mainland China (no proxy required) via
# Tsinghua PyPI mirror + PaddlePaddle official CN package index.
#
# Usage:
#   powershell -ExecutionPolicy Bypass -File scripts\setup_ocr_venv.ps1
#   powershell -ExecutionPolicy Bypass -File scripts\setup_ocr_venv.ps1 -Cuda cu126
#   powershell -ExecutionPolicy Bypass -File scripts\setup_ocr_venv.ps1 -Cuda cpu
param(
    [ValidateSet("cu126", "cu129", "cu118", "cpu")]
    [string]$Cuda = "cu126",
    [string]$PythonVersion = "3.11",
    [string]$PyPiMirror = "https://pypi.tuna.tsinghua.edu.cn/simple",
    [string]$PaddleIndexBase = "https://www.paddlepaddle.org.cn/packages/stable"
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
$VenvDir = Join-Path $RepoRoot ".venv-ocr"
$VenvPy = Join-Path $VenvDir "Scripts\python.exe"
$PaddleIndex = "$PaddleIndexBase/$Cuda/"

function Find-LocalPython {
    # Prefer existing local Python 3.10 - 3.12 so venv creation needs zero GitHub download in Mainland China.
    $candidates = @()
    foreach ($cmd in @("py")) {
        if (Get-Command $cmd -ErrorAction SilentlyContinue) {
            foreach ($ver in @("-3.11", "-3.12", "-3.10")) {
                try {
                    $p = (& py $ver -c "import sys; print(sys.executable)" 2>$null | Select-Object -First 1)
                    if ($p -and (Test-Path $p.Trim())) { $candidates += $p.Trim() }
                } catch {}
            }
        }
    }
    $searchPaths = @(
        "C:\ProgramData\Anaconda3\envs\*\python.exe",
        "$env:USERPROFILE\.conda\envs\*\python.exe",
        "$env:USERPROFILE\miniconda3\envs\*\python.exe",
        "$env:USERPROFILE\anaconda3\envs\*\python.exe",
        "$env:LOCALAPPDATA\Programs\Python\Python311\python.exe",
        "$env:LOCALAPPDATA\Programs\Python\Python312\python.exe",
        "$env:LOCALAPPDATA\Programs\Python\Python310\python.exe",
        "C:\Python311\python.exe",
        "C:\Python312\python.exe",
        "C:\Python310\python.exe",
        "C:\ProgramData\Anaconda3\python.exe"
    )
    foreach ($pattern in $searchPaths) {
        Get-Item $pattern -ErrorAction SilentlyContinue | ForEach-Object { $candidates += $_.FullName }
    }
    if (Get-Command python -ErrorAction SilentlyContinue) {
        $candidates += (Get-Command python).Source
    }

    foreach ($py in ($candidates | Select-Object -Unique)) {
        if (-not (Test-Path $py)) { continue }
        try {
            $verText = (& $py -c "import sys; print(f'{sys.version_info.major}.{sys.version_info.minor}')" 2>$null | Select-Object -First 1)
            if ($verText -match '^3\.(10|11|12)$') {
                return $py
            }
        } catch {}
    }
    return $null
}

Write-Host "[OpenDive] Setting up project-local OCR venv at: $VenvDir"
Write-Host "[OpenDive] CUDA=$Cuda | PyPI Mirror=$PyPiMirror | Paddle Index=$PaddleIndex"

$HasUv = $null -ne (Get-Command uv -ErrorAction SilentlyContinue)
$BasePy = Find-LocalPython

if ($HasUv) {
    if ($BasePy) {
        Write-Host "[OpenDive] Creating .venv-ocr with uv using local base Python: $BasePy"
        uv venv $VenvDir --python $BasePy --seed --clear
    } else {
        Write-Host "[OpenDive] No local Python 3.10-3.12 found; letting uv download Python $PythonVersion (with CN mirror fallback)..."
        if (-not $env:UV_PYTHON_INSTALL_MIRROR) {
            $env:UV_PYTHON_INSTALL_MIRROR = "https://registry.npmmirror.com/-/binary/python-build-standalone"
        }
        uv venv $VenvDir --python $PythonVersion --seed --clear
    }

    if ($Cuda -eq "cpu") {
        Write-Host "[OpenDive] Installing paddlepaddle (CPU) via $PyPiMirror..."
        uv pip install --python $VenvPy --index-url $PyPiMirror paddlepaddle
    } else {
        Write-Host "[OpenDive] Installing paddlepaddle-gpu ($Cuda) via $PaddleIndex + $PyPiMirror..."
        uv pip install --python $VenvPy `
            --index-url $PyPiMirror `
            --extra-index-url $PaddleIndex `
            --index-strategy unsafe-best-match `
            paddlepaddle-gpu
    }

    Write-Host "[OpenDive] Installing paddleocr>=3.7.0 (PP-OCRv6) via $PyPiMirror..."
    uv pip install --python $VenvPy --index-url $PyPiMirror "paddleocr>=3.7.0"
} else {
    if (-not $BasePy) {
        throw "No Python 3.10-3.12 found and `uv` is not installed. Please install Python 3.11 or `uv` first."
    }
    Write-Host "[OpenDive] Creating .venv-ocr with $BasePy -m venv..."
    if (Test-Path $VenvDir) { Remove-Item -Recurse -Force $VenvDir }
    & $BasePy -m venv $VenvDir
    & $VenvPy -m pip install --upgrade pip -i $PyPiMirror

    if ($Cuda -eq "cpu") {
        & $VenvPy -m pip install -i $PyPiMirror paddlepaddle
    } else {
        & $VenvPy -m pip install `
            -i $PaddleIndex `
            --extra-index-url $PyPiMirror `
            paddlepaddle-gpu
    }
    & $VenvPy -m pip install -i $PyPiMirror "paddleocr>=3.7.0"
}

Write-Host "[OpenDive] Verifying Paddle GPU + PaddleOCR (PP-OCRv6) installation..."
$verifyScript = @"
import paddle, paddleocr
print('python:', __import__('sys').executable)
print('paddle:', paddle.__version__, 'cuda_compiled:', paddle.is_compiled_with_cuda(), 'gpu_count:', paddle.device.cuda.device_count() if paddle.is_compiled_with_cuda() else 0)
print('paddleocr:', paddleocr.__version__)
assert tuple(int(x) for x in paddleocr.__version__.split('.')[:2]) >= (3, 7), 'paddleocr < 3.7.0 does not support PP-OCRv6'
"@
$tmpVerify = Join-Path $env:TEMP "opendive_verify_ocr_venv.py"
[System.IO.File]::WriteAllText($tmpVerify, $verifyScript, [System.Text.UTF8Encoding]::new($false))
try {
    & $VenvPy $tmpVerify
} finally {
    Remove-Item -Force $tmpVerify -ErrorAction SilentlyContinue
}
Write-Host "[OpenDive] Ready! OpenDive automatically prefers .venv-ocr\Scripts\python.exe (PP-OCRv6_medium GPU)."

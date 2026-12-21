#!/usr/bin/env python3
"""Persistent PaddleOCR (with automatic RapidOCR-Paddle fallback) NDJSON worker for OpenDive."""
import base64
import ctypes
import json
import os
import site
import sys
import time
import traceback

# Keep protocol stdout strictly clean; redirect library prints/logs to stderr.
_PROTO_OUT = sys.stdout
sys.stdout = sys.stderr

os.environ.setdefault("DISABLE_MODEL_SOURCE_CHECK", "True")
os.environ.setdefault("GLOG_minloglevel", "2")
os.environ.setdefault("FLAGS_minloglevel", "2")
os.environ.setdefault("KMP_DUPLICATE_LIB_OK", "TRUE")


def _prepare_paddle_dlls():
    """Prepend paddle/libs before Anaconda's MKL/OpenMP DLLs to avoid Win32 error 182."""
    candidates = []
    for base in list(site.getsitepackages()) + [site.getusersitepackages()]:
        if not base:
            continue
        p = os.path.join(base, "paddle", "libs")
        if os.path.isdir(p) and p not in candidates:
            candidates.append(p)
    for libs_dir in candidates:
        os.environ["PATH"] = libs_dir + os.pathsep + os.environ.get("PATH", "")
        if hasattr(os, "add_dll_directory"):
            try:
                os.add_dll_directory(libs_dir)
            except OSError:
                pass
        for dll in ("libiomp5md.dll", "mklml.dll"):
            full = os.path.join(libs_dir, dll)
            if os.path.isfile(full):
                try:
                    ctypes.CDLL(full)
                except OSError:
                    pass


_prepare_paddle_dlls()

_PADDLE_ENGINES = {}
_RAPID_ENGINE = None


def _emit(obj):
    _PROTO_OUT.write(json.dumps(obj, ensure_ascii=False) + "\n")
    _PROTO_OUT.flush()


def _get_paddle_engine(lang: str):
    key = (lang or "ch").strip().lower() or "ch"
    if key in _PADDLE_ENGINES:
        return _PADDLE_ENGINES[key]
    from paddleocr import PaddleOCR

    try:
        engine = PaddleOCR(use_angle_cls=False, lang=key, show_log=False, enable_mkldnn=False)
    except TypeError:
        try:
            engine = PaddleOCR(use_angle_cls=False, lang=key, show_log=False)
        except TypeError:
            engine = PaddleOCR(use_angle_cls=False, lang=key)
    _PADDLE_ENGINES[key] = engine
    return engine


def _get_rapid_engine():
    global _RAPID_ENGINE
    if _RAPID_ENGINE is not None:
        return _RAPID_ENGINE
    from rapidocr_onnxruntime import RapidOCR

    _RAPID_ENGINE = RapidOCR()
    return _RAPID_ENGINE


def _decode_bgr_image(req):
    import numpy as np

    if req.get("bgr_base64") and req.get("width") and req.get("height"):
        raw = base64.b64decode(req["bgr_base64"])
        w = int(req["width"])
        h = int(req["height"])
        stride = int(req.get("stride") or (w * 3))
        arr = np.frombuffer(raw, dtype=np.uint8)
        rows = arr.reshape((h, stride))
        return rows[:, : w * 3].reshape((h, w, 3)).copy()

    if req.get("png_path"):
        import cv2

        img = cv2.imread(req["png_path"], cv2.IMREAD_COLOR)
        if img is None:
            raise RuntimeError(f"Failed reading image: {req['png_path']}")
        return img

    if req.get("png_base64"):
        import cv2

        raw = base64.b64decode(req["png_base64"])
        arr = np.frombuffer(raw, dtype=np.uint8)
        img = cv2.imdecode(arr, cv2.IMREAD_COLOR)
        if img is None:
            raise RuntimeError("Failed decoding png_base64")
        return img

    raise ValueError("Missing image input (bgr_base64, png_base64, or png_path)")


def _format_item(box_raw, text, score, offset_x, offset_y):
    pts = [
        [int(round(float(pt[0]))) + offset_x, int(round(float(pt[1]))) + offset_y]
        for pt in box_raw
    ]
    xs = [p[0] for p in pts]
    ys = [p[1] for p in pts]
    x0, x1 = min(xs), max(xs)
    y0, y1 = min(ys), max(ys)
    return {
        "text": str(text),
        "score": round(float(score), 4),
        "box": pts,
        "bbox": {"x": x0, "y": y0, "w": max(1, x1 - x0), "h": max(1, y1 - y0)},
        "center": {"x": (x0 + x1) // 2, "y": (y0 + y1) // 2},
    }


def _run_paddle(img, lang, min_score, contains, offset_x, offset_y):
    engine = _get_paddle_engine(lang)
    try:
        res = engine.ocr(img, cls=False)
    except TypeError:
        res = engine.ocr(img)

    items = []
    if isinstance(res, list):
        lines = res[0] if (len(res) == 1 and isinstance(res[0], list)) else res
        for entry in (lines or []):
            if not isinstance(entry, (list, tuple)) or len(entry) < 2:
                continue
            box_raw, rec = entry[0], entry[1]
            if not isinstance(rec, (list, tuple)) or len(rec) < 2:
                continue
            text, score = str(rec[0]), float(rec[1])
            if score < min_score:
                continue
            if contains and contains.lower() not in text.lower():
                continue
            items.append(_format_item(box_raw, text, score, offset_x, offset_y))
    return "paddleocr", items


def _run_rapid(img, min_score, contains, offset_x, offset_y):
    engine = _get_rapid_engine()
    res, _ = engine(img)
    items = []
    for entry in (res or []):
        if not isinstance(entry, (list, tuple)) or len(entry) < 3:
            continue
        box_raw, text, score = entry[0], str(entry[1]), float(entry[2])
        if score < min_score:
            continue
        if contains and contains.lower() not in text.lower():
            continue
        items.append(_format_item(box_raw, text, score, offset_x, offset_y))
    return "rapidocr-paddle", items


def _run_ocr(req):
    t0 = time.perf_counter()
    lang = req.get("lang") or "ch"
    min_score = float(req.get("min_score", 0.5))
    offset_x = int(req.get("offset_x", 0))
    offset_y = int(req.get("offset_y", 0))
    contains = (req.get("contains") or "").strip()
    preferred = (req.get("engine") or "auto").strip().lower()

    img = _decode_bgr_image(req)

    fallback_reason = None
    if preferred == "rapidocr":
        engine_used, items = _run_rapid(img, min_score, contains, offset_x, offset_y)
    elif preferred == "paddleocr":
        engine_used, items = _run_paddle(img, lang, min_score, contains, offset_x, offset_y)
    else:
        try:
            engine_used, items = _run_paddle(img, lang, min_score, contains, offset_x, offset_y)
        except Exception as paddle_exc:
            fallback_reason = f"{type(paddle_exc).__name__}: {paddle_exc}"
            engine_used, items = _run_rapid(img, min_score, contains, offset_x, offset_y)

    elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 2)
    out = {
        "ok": True,
        "engine": engine_used,
        "lang": lang,
        "elapsed_ms": elapsed_ms,
        "count": len(items),
        "items": items,
        "full_text": "\n".join(it["text"] for it in items),
    }
    if fallback_reason:
        out["fallback_note"] = fallback_reason[:240]
    return out


def main():
    _emit({"ready": True, "python": sys.executable})
    for raw_line in sys.stdin:
        line = raw_line.strip()
        if not line:
            continue
        req_id = None
        try:
            req = json.loads(line)
            req_id = req.get("id")
            if req.get("op") == "ping":
                _emit({"id": req_id, "ok": True, "pong": True})
                continue
            if req.get("op") == "shutdown":
                _emit({"id": req_id, "ok": True})
                break
            out = _run_ocr(req)
            out["id"] = req_id
            _emit(out)
        except Exception as exc:
            _emit(
                {
                    "id": req_id,
                    "ok": False,
                    "error": f"{type(exc).__name__}: {exc}",
                    "trace": traceback.format_exc().splitlines()[-3:],
                }
            )


if __name__ == "__main__":
    main()

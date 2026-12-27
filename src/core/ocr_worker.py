#!/usr/bin/env python3
"""Persistent GPU-capable PaddleOCR (PP-OCRv6 / v5 / v4 + RapidOCR fallback) NDJSON worker for OpenDive."""
import base64
import ctypes
import glob
import json
import os
import site
import sys
import time
import traceback

# Force UTF-8 on stdio so Chinese Windows (cp936/GBK default) never corrupts JSON protocol frames.
for _stream in (sys.stdin, sys.stdout, sys.stderr):
    if hasattr(_stream, "reconfigure"):
        try:
            _stream.reconfigure(encoding="utf-8", errors="replace")
        except Exception:
            pass

# Keep protocol stdout strictly clean; redirect library prints/logs to stderr.
_PROTO_OUT = sys.stdout
sys.stdout = sys.stderr

os.environ.setdefault("DISABLE_MODEL_SOURCE_CHECK", "True")
os.environ.setdefault("PADDLE_PDX_DISABLE_MODEL_SOURCE_CHECK", "True")
os.environ.setdefault("GLOG_minloglevel", "2")
os.environ.setdefault("FLAGS_minloglevel", "2")
os.environ.setdefault("KMP_DUPLICATE_LIB_OK", "TRUE")


def _prepare_paddle_dlls():
    """Prepend paddle/libs & CUDA/cuDNN DLL dirs before Anaconda's MKL/OpenMP DLLs."""
    candidates = []
    prefix_dirs = [sys.prefix, os.path.dirname(sys.executable)]
    for base in list(site.getsitepackages()) + [site.getusersitepackages()]:
        if not base or not os.path.isdir(base):
            continue
        p = os.path.join(base, "paddle", "libs")
        if os.path.isdir(p) and p not in candidates:
            candidates.append(p)
        for nv_bin in glob.glob(os.path.join(base, "nvidia", "*", "bin")):
            if os.path.isdir(nv_bin) and nv_bin not in candidates:
                candidates.append(nv_bin)
        for nv_lib in glob.glob(os.path.join(base, "nvidia", "*", "lib")):
            if os.path.isdir(nv_lib) and nv_lib not in candidates:
                candidates.append(nv_lib)
    for pref in prefix_dirs:
        lib_bin = os.path.join(pref, "Library", "bin")
        if os.path.isdir(lib_bin) and lib_bin not in candidates:
            candidates.append(lib_bin)
    cuda_root = os.environ.get("CUDA_PATH")
    if cuda_root:
        cbin = os.path.join(cuda_root, "bin")
        if os.path.isdir(cbin) and cbin not in candidates:
            candidates.append(cbin)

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


def _detect_paddle_cuda():
    try:
        import paddle

        if paddle.is_compiled_with_cuda() and paddle.device.cuda.device_count() > 0:
            return True, None
        return False, "paddle is CPU-only or no CUDA GPU detected"
    except Exception as exc:
        return False, f"paddle import failed: {exc}"


def _resolve_gpu(use_gpu_pref):
    cuda_ok, reason = _detect_paddle_cuda()
    if use_gpu_pref is False:
        return False, None
    if use_gpu_pref is True:
        if cuda_ok:
            return True, None
        return False, f"GPU requested but unavailable ({reason}); fell back to CPU"
    return cuda_ok, None


def _paddleocr_version_tuple():
    try:
        import paddleocr

        raw = str(getattr(paddleocr, "__version__", "2.0.0"))
        parts = []
        for seg in raw.split(".")[:3]:
            digits = "".join(ch for ch in seg if ch.isdigit())
            parts.append(int(digits) if digits else 0)
        while len(parts) < 3:
            parts.append(0)
        return tuple(parts), raw
    except Exception:
        return (0, 0, 0), "unknown"


def _normalize_model_tier(model_raw):
    m = (model_raw or "medium").strip().lower()
    if not m:
        return "medium"
    aliases = {
        "tiny": "tiny",
        "nano": "tiny",
        "lite": "tiny",
        "small": "small",
        "mobile": "small",
        "fast": "small",
        "med": "medium",
        "medium": "medium",
        "balanced": "medium",
        "default": "medium",
        "server": "medium",
        "high": "medium",
        "large": "medium",
    }
    return aliases.get(m, m)


def _build_paddle_engine_v2(lang: str, use_gpu: bool, model_tier: str):
    from paddleocr import PaddleOCR

    kwargs = {
        "lang": lang,
        "use_gpu": use_gpu,
        "show_log": False,
        "use_angle_cls": False,
        "ocr_version": "PP-OCRv4",
    }
    if not use_gpu:
        kwargs["enable_mkldnn"] = False

    if model_tier == "tiny":
        kwargs["det_limit_side_len"] = 768
    elif model_tier == "small":
        kwargs["det_limit_side_len"] = 960
    else:
        kwargs["det_limit_side_len"] = 1280
        kwargs["det_db_unclip_ratio"] = 1.6

    meta = {
        "ocr_version": "PP-OCRv4",
        "det_model": f"ch_PP-OCRv4_det ({lang})",
        "rec_model": f"ch_PP-OCRv4_rec ({lang})",
    }
    try:
        return PaddleOCR(**kwargs), meta
    except TypeError:
        for drop_key in ("enable_mkldnn", "det_db_unclip_ratio", "det_limit_side_len", "show_log", "ocr_version"):
            kwargs.pop(drop_key, None)
            try:
                return PaddleOCR(**kwargs), meta
            except TypeError:
                continue
        return PaddleOCR(lang=lang, use_gpu=use_gpu), meta


def _build_paddle_engine_v3(lang: str, use_gpu: bool, model_tier: str, ver_tuple):
    from paddleocr import PaddleOCR

    device = "gpu:0" if use_gpu else "cpu"
    supports_v6 = ver_tuple >= (3, 7, 0)

    if supports_v6:
        # PP-OCRv6 (introduced in PaddleOCR 3.7.0): tiny / small / medium (unified 50 languages)
        if model_tier == "tiny":
            det_name, rec_name = "PP-OCRv6_tiny_det", "PP-OCRv6_tiny_rec"
        elif model_tier == "small":
            det_name, rec_name = "PP-OCRv6_small_det", "PP-OCRv6_small_rec"
        elif model_tier == "medium":
            det_name, rec_name = "PP-OCRv6_medium_det", "PP-OCRv6_medium_rec"
        else:
            det_name, rec_name = f"{model_tier}_det", f"{model_tier}_rec"
        ocr_ver_label = "PP-OCRv6"
    else:
        # PaddleOCR 3.0 - 3.6: PP-OCRv5 fallback
        if model_tier in ("tiny", "small"):
            det_name, rec_name = "PP-OCRv5_mobile_det", "PP-OCRv5_mobile_rec"
        else:
            det_name, rec_name = "PP-OCRv5_server_det", "PP-OCRv5_server_rec"
        ocr_ver_label = "PP-OCRv5"

    kwargs = {
        "text_detection_model_name": det_name,
        "text_recognition_model_name": rec_name,
        "use_doc_orientation_classify": False,
        "use_doc_unwarping": False,
        "use_textline_orientation": False,
        "device": device,
    }
    if not supports_v6 and lang:
        kwargs["lang"] = lang

    meta = {
        "ocr_version": ocr_ver_label,
        "det_model": det_name,
        "rec_model": rec_name,
    }
    try:
        return PaddleOCR(**kwargs), meta
    except Exception:
        # Fallback without explicit model names if a specific checkpoint is unavailable
        fb_kwargs = {
            "use_doc_orientation_classify": False,
            "use_doc_unwarping": False,
            "use_textline_orientation": False,
            "device": device,
        }
        if lang:
            fb_kwargs["lang"] = lang
        meta["ocr_version"] = f"{ocr_ver_label}-fallback"
        return PaddleOCR(**fb_kwargs), meta


def _get_paddle_engine(lang: str, use_gpu: bool, model_tier: str):
    ver_tuple, ver_str = _paddleocr_version_tuple()
    lang_key = (lang or "ch").strip().lower() or "ch"
    cache_key = (lang_key, bool(use_gpu), model_tier)
    if cache_key in _PADDLE_ENGINES:
        return _PADDLE_ENGINES[cache_key]
    if ver_tuple >= (3, 0, 0):
        engine, meta = _build_paddle_engine_v3(lang_key, use_gpu, model_tier, ver_tuple)
    else:
        engine, meta = _build_paddle_engine_v2(lang_key, use_gpu, model_tier)
    meta["paddleocr_version"] = ver_str
    _PADDLE_ENGINES[cache_key] = (engine, meta, ver_tuple)
    return engine, meta, ver_tuple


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

    img_path = req.get("image_path") or req.get("png_path")
    if img_path:
        import cv2

        if not os.path.isfile(img_path):
            raise FileNotFoundError(f"Image file not found: {img_path}")
        arr = np.fromfile(img_path, dtype=np.uint8)
        img = cv2.imdecode(arr, cv2.IMREAD_COLOR)
        if img is None:
            raise RuntimeError(f"Failed decoding image file: {img_path}")
        return img

    img_b64 = req.get("image_base64") or req.get("png_base64")
    if img_b64:
        import cv2

        raw = base64.b64decode(img_b64)
        arr = np.frombuffer(raw, dtype=np.uint8)
        img = cv2.imdecode(arr, cv2.IMREAD_COLOR)
        if img is None:
            raise RuntimeError("Failed decoding image_base64")
        return img

    raise ValueError("Missing image input (bgr_base64, image_path/png_path, or image_base64/png_base64)")


def _apply_roi_if_requested(img, roi, offset_x, offset_y):
    if not isinstance(roi, dict):
        return img, offset_x, offset_y
    h, w = img.shape[:2]
    rx = max(0, min(w - 1, int(roi.get("x", 0))))
    ry = max(0, min(h - 1, int(roi.get("y", 0))))
    rw = max(1, min(w - rx, int(roi.get("w", w - rx))))
    rh = max(1, min(h - ry, int(roi.get("h", h - ry))))
    return img[ry : ry + rh, rx : rx + rw].copy(), offset_x + rx, offset_y + ry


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


def _extract_v3_page_dict(page):
    if isinstance(page, dict):
        return page.get("res", page) if isinstance(page.get("res"), dict) else page
    if hasattr(page, "json"):
        j = page.json
        if isinstance(j, dict):
            return j.get("res", j) if isinstance(j.get("res"), dict) else j
    if hasattr(page, "get"):
        return page
    return None


def _parse_paddle_result(res, min_score, contains, offset_x, offset_y):
    items = []
    if not isinstance(res, (list, tuple)):
        res = list(res) if res is not None else []
    if not res:
        return items

    # PaddleOCR 3.x / 3.7+ (PP-OCRv5 & PP-OCRv6) predict() Result/dict output
    first_dict = _extract_v3_page_dict(res[0])
    if first_dict is not None and ("rec_texts" in first_dict or "dt_polys" in first_dict or "rec_polys" in first_dict):
        for page in res:
            pd = _extract_v3_page_dict(page)
            if pd is None:
                continue
            polys = pd.get("rec_polys")
            if polys is None:
                polys = pd.get("dt_polys")
            if polys is None:
                polys = []
            texts = pd.get("rec_texts") or []
            scores = pd.get("rec_scores") or []
            for box_raw, text, score in zip(polys, texts, scores):
                sc = float(score)
                txt = str(text)
                if sc < min_score:
                    continue
                if contains and contains.lower() not in txt.lower():
                    continue
                items.append(_format_item(box_raw, txt, sc, offset_x, offset_y))
        return items

    # PaddleOCR 2.x list-of-lines output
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
    return items


def _run_paddle(img, lang, min_score, contains, offset_x, offset_y, use_gpu, model_tier):
    engine, meta, ver_tuple = _get_paddle_engine(lang, use_gpu, model_tier)
    if ver_tuple >= (3, 0, 0) and hasattr(engine, "predict"):
        res = engine.predict(img)
    else:
        try:
            res = engine.ocr(img, cls=False)
        except TypeError:
            res = engine.ocr(img)
    items = _parse_paddle_result(res, min_score, contains, offset_x, offset_y)
    return "paddleocr", items, meta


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
    return "rapidocr-paddle", items, {"ocr_version": "rapidocr"}


def _run_ocr(req):
    t0 = time.perf_counter()
    lang = req.get("lang") or "ch"
    min_score = float(req.get("min_score", 0.5))
    offset_x = int(req.get("offset_x", 0))
    offset_y = int(req.get("offset_y", 0))
    contains = (req.get("contains") or "").strip()
    preferred = (req.get("engine") or "auto").strip().lower()
    model_tier = _normalize_model_tier(req.get("model") or req.get("ocr_model") or "medium")
    use_gpu_pref = req.get("use_gpu", None)
    use_gpu, device_note = _resolve_gpu(use_gpu_pref)

    img = _decode_bgr_image(req)
    full_h, full_w = img.shape[:2]
    if not req.get("bgr_base64") and isinstance(req.get("roi"), dict):
        img, offset_x, offset_y = _apply_roi_if_requested(img, req["roi"], offset_x, offset_y)

    fallback_reason = None
    device_used = "gpu" if use_gpu else "cpu"
    meta = {}
    if preferred == "rapidocr":
        engine_used, items, meta = _run_rapid(img, min_score, contains, offset_x, offset_y)
        device_used = "cpu"
    elif preferred == "paddleocr":
        try:
            engine_used, items, meta = _run_paddle(
                img, lang, min_score, contains, offset_x, offset_y, use_gpu, model_tier
            )
        except Exception as gpu_exc:
            if use_gpu:
                device_note = f"GPU PaddleOCR failed ({type(gpu_exc).__name__}: {gpu_exc}); retried on CPU"
                device_used = "cpu"
                engine_used, items, meta = _run_paddle(
                    img, lang, min_score, contains, offset_x, offset_y, False, model_tier
                )
            else:
                raise
    else:
        try:
            engine_used, items, meta = _run_paddle(
                img, lang, min_score, contains, offset_x, offset_y, use_gpu, model_tier
            )
        except Exception as paddle_exc:
            if use_gpu:
                try:
                    device_note = f"GPU PaddleOCR failed ({type(paddle_exc).__name__}: {paddle_exc}); retried on CPU"
                    device_used = "cpu"
                    engine_used, items, meta = _run_paddle(
                        img, lang, min_score, contains, offset_x, offset_y, False, model_tier
                    )
                except Exception as cpu_exc:
                    fallback_reason = f"{type(cpu_exc).__name__}: {cpu_exc}"
                    device_used = "cpu"
                    engine_used, items, meta = _run_rapid(img, min_score, contains, offset_x, offset_y)
            else:
                fallback_reason = f"{type(paddle_exc).__name__}: {paddle_exc}"
                device_used = "cpu"
                engine_used, items, meta = _run_rapid(img, min_score, contains, offset_x, offset_y)

    elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 2)
    out = {
        "ok": True,
        "engine": engine_used,
        "device": device_used,
        "model": model_tier,
        "ocr_version": meta.get("ocr_version"),
        "paddleocr_version": meta.get("paddleocr_version"),
        "det_model": meta.get("det_model"),
        "rec_model": meta.get("rec_model"),
        "lang": lang,
        "image_width": int(full_w),
        "image_height": int(full_h),
        "elapsed_ms": elapsed_ms,
        "count": len(items),
        "items": items,
        "full_text": "\n".join(it["text"] for it in items),
    }
    if device_note:
        out["device_note"] = device_note[:240]
    if fallback_reason:
        out["fallback_note"] = fallback_reason[:240]
    return out


def main():
    cuda_ok, _ = _detect_paddle_cuda()
    _, ver_str = _paddleocr_version_tuple()
    _emit({"ready": True, "python": sys.executable, "cuda": cuda_ok, "paddleocr": ver_str})
    for raw_line in sys.stdin:
        line = raw_line.strip()
        if not line:
            continue
        req_id = None
        try:
            req = json.loads(line)
            req_id = req.get("id")
            if req.get("op") == "ping":
                _emit({"id": req_id, "ok": True, "pong": True, "cuda": cuda_ok, "paddleocr": ver_str})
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

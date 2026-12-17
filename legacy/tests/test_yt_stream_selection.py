#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""
test_yt_stream_selection.py — YouTube 设备自适应探测与选流配比单元测试。
覆盖：显卡硬解分类、多设备画像选流、多语言配音/DRC 排除、竖屏短边、HDR/帧率/协议权重、
字幕提取、有声优先、脏数据容错与本机真实探测。
"""

import os
import sys

_THIS_DIR = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, _THIS_DIR)
sys.path.insert(0, os.path.dirname(_THIS_DIR))

import bili_clipboard_dolby as D

PASSED = 0
FAILED = 0


def check(name: str, cond: bool, detail: str = ""):
    global PASSED, FAILED
    if cond:
        PASSED += 1
        print(f"  [PASS] {name}")
    else:
        FAILED += 1
        print(f"  [FAIL] {name}" + (f" ({detail})" if detail else ""))


def _sample_info():
    """构造覆盖 4K/2K/1080p × AV1/VP9/H.264 × 60/30fps + Opus/AAC + DRC + 字幕的样本。"""
    return {
        "title": "Test 4K60 Video",
        "language": "en",
        "is_live": False,
        "http_headers": {"User-Agent": "Mozilla/5.0 TestAgent"},
        "subtitles": {
            "zh-Hans": [{"ext": "vtt", "url": "https://cdn.example/sub_zh.vtt"}],
        },
        "automatic_captions": {
            "en": [{"ext": "vtt", "url": "https://cdn.example/sub_en_auto.vtt"}],
        },
        "formats": [
            # storyboard (应过滤)
            {"format_id": "sb0", "ext": "mhtml", "protocol": "mhtml",
             "vcodec": "none", "acodec": "none", "url": "https://i.ytimg.com/sb0"},
            # 4K 2160p
            {"format_id": "401", "width": 3840, "height": 2160, "fps": 60, "vbr": 16000,
             "vcodec": "av01.0.12M.08", "acodec": "none", "protocol": "https",
             "url": "https://cdn.example/4k_av1"},
            {"format_id": "315", "width": 3840, "height": 2160, "fps": 60, "vbr": 18000,
             "vcodec": "vp9", "acodec": "none", "protocol": "https",
             "url": "https://cdn.example/4k_vp9"},
            # 2K 1440p
            {"format_id": "400", "width": 2560, "height": 1440, "fps": 60, "vbr": 7500,
             "vcodec": "av01.0.09M.08", "acodec": "none", "protocol": "https",
             "url": "https://cdn.example/2k_av1"},
            {"format_id": "308", "width": 2560, "height": 1440, "fps": 60, "vbr": 9000,
             "vcodec": "vp9", "acodec": "none", "protocol": "https",
             "url": "https://cdn.example/2k_vp9"},
            # 1080p
            {"format_id": "399", "width": 1920, "height": 1080, "fps": 60, "vbr": 2600,
             "vcodec": "av01.0.08M.08", "acodec": "none", "protocol": "https",
             "url": "https://cdn.example/1080_av1"},
            {"format_id": "303", "width": 1920, "height": 1080, "fps": 60, "vbr": 3200,
             "vcodec": "vp9", "acodec": "none", "protocol": "https",
             "url": "https://cdn.example/1080_vp9_60"},
            {"format_id": "248", "width": 1920, "height": 1080, "fps": 30, "vbr": 2200,
             "vcodec": "vp9", "acodec": "none", "protocol": "https",
             "url": "https://cdn.example/1080_vp9_30"},
            {"format_id": "299", "width": 1920, "height": 1080, "fps": 60, "vbr": 3400,
             "vcodec": "avc1.64002a", "acodec": "none", "protocol": "https",
             "url": "https://cdn.example/1080_avc_60"},
            # Audio（含 DRC，DRC 码率略高应被排除）
            {"format_id": "140", "vcodec": "none", "acodec": "mp4a.40.2",
             "abr": 128.0, "protocol": "https", "url": "https://cdn.example/aac128"},
            {"format_id": "251", "vcodec": "none", "acodec": "opus",
             "abr": 128.668, "protocol": "https", "url": "https://cdn.example/opus_raw"},
            {"format_id": "251-drc", "format_note": "medium, DRC", "vcodec": "none",
             "acodec": "opus", "abr": 129.433, "protocol": "https",
             "url": "https://cdn.example/opus_drc"},
        ],
    }


def main():
    print("=== 1. 显卡硬解能力分类测试（含工作站与移动端后缀）===")
    check("RTX 5060 支持 AV1+VP9", D._classify_gpu_hwdec(["NVIDIA GeForce RTX 5060"]) == (True, True))
    check("RTX 3060 支持 AV1+VP9", D._classify_gpu_hwdec(["NVIDIA GeForce RTX 3060 Laptop GPU"]) == (True, True))
    check("Quadro RTX 4000 (Turing) 排除 AV1 仅 VP9", D._classify_gpu_hwdec(["NVIDIA Quadro RTX 4000"]) == (False, True))
    check("RTX PRO 2000 Blackwell 支持 AV1", D._classify_gpu_hwdec(["NVIDIA RTX PRO 2000 Blackwell"]) == (True, True))
    check("NVIDIA T1000 支持 VP9", D._classify_gpu_hwdec(["NVIDIA T1000"]) == (False, True))
    check("RTX 2080 仅 VP9 不硬解 AV1", D._classify_gpu_hwdec(["NVIDIA GeForce RTX 2080 Ti"]) == (False, True))
    check("GTX 1060 仅 VP9 不硬解 AV1", D._classify_gpu_hwdec(["NVIDIA GeForce GTX 1060 6GB"]) == (False, True))
    check("AMD RX 6700 XT 支持 AV1", D._classify_gpu_hwdec(["AMD Radeon RX 6700 XT"]) == (True, True))
    check("AMD RX 6800M 移动端支持 AV1", D._classify_gpu_hwdec(["AMD Radeon RX 6800M"]) == (True, True))
    check("AMD RX 7700S 移动端支持 AV1", D._classify_gpu_hwdec(["AMD Radeon RX 7700S"]) == (True, True))
    check("AMD RX 6500 XT / 6500M (Navi24) 排除 AV1",
          D._classify_gpu_hwdec(["AMD Radeon RX 6500 XT"]) == (False, True)
          and D._classify_gpu_hwdec(["AMD Radeon RX 6500M"]) == (False, True))
    check("AMD Radeon 610M / 860M 支持 AV1",
          D._classify_gpu_hwdec(["AMD Radeon 610M"]) == (True, True)
          and D._classify_gpu_hwdec(["AMD Radeon 860M"]) == (True, True))
    check("Intel Iris Xe / UHD 710 支持 AV1",
          D._classify_gpu_hwdec(["Intel(R) Iris(R) Xe Graphics"]) == (True, True)
          and D._classify_gpu_hwdec(["Intel(R) UHD Graphics 710"]) == (True, True))
    check("Intel UHD 630 仅 VP9", D._classify_gpu_hwdec(["Intel(R) UHD Graphics 630"]) == (False, True))
    check("老旧显卡回退仅 H.264", D._classify_gpu_hwdec(["NVIDIA GeForce GT 710"]) == (False, False))
    check("双显卡(AMD 核显 + RTX 5060)取并集支持 AV1",
          D._classify_gpu_hwdec(["AMD Radeon(TM) Graphics", "NVIDIA GeForce RTX 5060"]) == (True, True))

    print("\n=== 2. 多设备画像选流配比 + DRC 排除 + 字幕提取 ===")
    info = _sample_info()

    p_4k_av1 = {"max_height": 2160, "refresh_hz": 60, "av1_hwdec": True, "vp9_hwdec": True,
                "codec_weights": {"av1": 3, "vp9": 2, "avc": 1}}
    r1 = D.pick_yt_streams(info, p_4k_av1)
    check("4K+AV1 设备选中 2160p AV1", r1["video_url"] == "https://cdn.example/4k_av1", r1.get("vdesc"))
    check("排除 DRC 选中原始 Opus 音轨", r1["audio_url"] == "https://cdn.example/opus_raw", r1.get("adesc"))
    check("直链模式提取中英字幕直链",
          r1["sub_urls"] == ["https://cdn.example/sub_zh.vtt", "https://cdn.example/sub_en_auto.vtt"],
          str(r1.get("sub_urls")))

    p_2k_vp9 = {"max_height": 1440, "refresh_hz": 60, "av1_hwdec": False, "vp9_hwdec": True,
                "codec_weights": {"vp9": 3, "avc": 2, "av1": 0}}
    r2 = D.pick_yt_streams(info, p_2k_vp9)
    check("2K+VP9 设备选中 1440p VP9（避开 4K 与 AV1）",
          r2["video_url"] == "https://cdn.example/2k_vp9", r2.get("vdesc"))

    p_1080_avc = {"max_height": 1080, "refresh_hz": 60, "av1_hwdec": False, "vp9_hwdec": False,
                  "codec_weights": {"avc": 3, "vp9": 1, "av1": 0}}
    r3 = D.pick_yt_streams(info, p_1080_avc)
    check("1080p+老卡选中 1080p60 H.264（非 AV1/VP9）",
          r3["video_url"] == "https://cdn.example/1080_avc_60",
          r3.get("vdesc"))

    p_1080_vp9 = {"max_height": 1080, "refresh_hz": 60, "av1_hwdec": False, "vp9_hwdec": True,
                  "codec_weights": {"vp9": 3, "avc": 2, "av1": 0}}
    r4 = D.pick_yt_streams(info, p_1080_vp9)
    check("1080p+VP9 设备选中 1080p60 VP9",
          r4["video_url"] == "https://cdn.example/1080_vp9_60", r4.get("vdesc"))

    print("\n=== 3. P0/P1 真实痛点回归（多语言 / 竖屏 / HDR / 帧率 / 协议 / 有声优先 / 脏数据）===")
    # P0-1: MrBeast 多语言配音轨（英语原声码率略低于意大利语/孟加拉语）
    multilang_info = {
        "title": "MrBeast Multi-Audio",
        "language": "en",
        "formats": [
            {"format_id": "303", "width": 1920, "height": 1080, "fps": 30, "vbr": 2000,
             "vcodec": "vp9", "acodec": "none", "protocol": "https", "url": "https://cdn.example/v"},
            {"format_id": "251-18", "language": "it", "format_note": "Italian",
             "vcodec": "none", "acodec": "opus", "abr": 132.416, "protocol": "https",
             "url": "https://cdn.example/it"},
            {"format_id": "251-19", "language": "bn", "format_note": "Bangla",
             "vcodec": "none", "acodec": "opus", "abr": 132.496, "protocol": "https",
             "url": "https://cdn.example/bn"},
            {"format_id": "251-20", "language": "en", "format_note": "English original (default)",
             "vcodec": "none", "acodec": "opus", "abr": 128.5, "protocol": "https",
             "url": "https://cdn.example/en_orig"},
            {"format_id": "251-20-drc", "language": "en", "format_note": "English original (default), DRC",
             "vcodec": "none", "acodec": "opus", "abr": 130.1, "protocol": "https",
             "url": "https://cdn.example/en_orig_drc"},
        ],
    }
    rm = D.pick_yt_streams(multilang_info, p_1080_vp9)
    check("P0-1/2 多语言+DRC 场景精准选中英文非DRC原声轨",
          rm["audio_url"] == "https://cdn.example/en_orig", rm.get("adesc"))

    # P0-3: 竖屏 1080x1920 在 1080p 屏上不应被压到 540x960
    portrait_info = {
        "title": "Portrait Short",
        "formats": [
            {"format_id": "303", "width": 1080, "height": 1920, "fps": 60, "vbr": 3000,
             "vcodec": "vp9", "acodec": "none", "protocol": "https", "url": "https://cdn.example/p1080"},
            {"format_id": "247", "width": 720, "height": 1280, "fps": 30, "vbr": 1500,
             "vcodec": "vp9", "acodec": "none", "protocol": "https", "url": "https://cdn.example/p720"},
            {"format_id": "244", "width": 540, "height": 960, "fps": 30, "vbr": 800,
             "vcodec": "vp9", "acodec": "none", "protocol": "https", "url": "https://cdn.example/p540"},
            {"format_id": "251", "vcodec": "none", "acodec": "opus", "abr": 128,
             "protocol": "https", "url": "https://cdn.example/a"},
        ],
    }
    rp = D.pick_yt_streams(portrait_info, p_1080_vp9)
    check("P0-3 竖屏 1080x1920 在 1080p 屏放行不压成 540x960",
          rp["video_url"] == "https://cdn.example/p1080", rp.get("vdesc"))

    # P1-5: 360p https vs 2160p m3u8 → 必须选 2160p m3u8
    proto_info = {
        "title": "HLS 4K Replay",
        "formats": [
            {"format_id": "18", "width": 640, "height": 360, "fps": 30, "tbr": 500,
             "vcodec": "avc1", "acodec": "mp4a", "protocol": "https", "url": "https://cdn.example/360"},
            {"format_id": "315", "width": 3840, "height": 2160, "fps": 60, "vbr": 18000,
             "vcodec": "vp09.00.51.08", "acodec": "none", "protocol": "m3u8_native",
             "url": "https://cdn.example/4k.m3u8"},
            {"format_id": "251", "vcodec": "none", "acodec": "opus", "abr": 128,
             "protocol": "https", "url": "https://cdn.example/a"},
        ],
    }
    rproto = D.pick_yt_streams(proto_info, p_4k_av1)
    check("P1-5 高清 m3u8 赢过低清 360p https",
          rproto["video_url"] == "https://cdn.example/4k.m3u8", rproto.get("vdesc"))

    # P1-6: HDR10 VP9 赢过 SDR AV1；1080p60 8000kbps VP9 赢过 1080p30 1500kbps AV1
    hdr_info = {
        "title": "HDR vs SDR",
        "formats": [
            {"format_id": "399", "width": 1920, "height": 1080, "fps": 60, "vbr": 3000,
             "dynamic_range": "SDR", "vcodec": "av01.0.08M.08", "acodec": "none",
             "protocol": "https", "url": "https://cdn.example/sdr_av1"},
            {"format_id": "335", "width": 1920, "height": 1080, "fps": 60, "vbr": 6500,
             "dynamic_range": "HDR10", "vcodec": "vp9.2", "acodec": "none",
             "protocol": "https", "url": "https://cdn.example/hdr_vp9"},
            {"format_id": "251", "vcodec": "none", "acodec": "opus", "abr": 128,
             "protocol": "https", "url": "https://cdn.example/a"},
        ],
    }
    rhdr = D.pick_yt_streams(hdr_info, p_4k_av1)
    check("P1-6 HDR10 VP9 优先于 SDR AV1",
          rhdr["video_url"] == "https://cdn.example/hdr_vp9", rhdr.get("vdesc"))

    fps_info = {
        "title": "60fps vs 30fps",
        "formats": [
            {"format_id": "399", "width": 1920, "height": 1080, "fps": 30, "vbr": 1500,
             "vcodec": "av01.0.08M.08", "acodec": "none", "protocol": "https", "url": "https://cdn.example/30_av1"},
            {"format_id": "303", "width": 1920, "height": 1080, "fps": 60, "vbr": 8000,
             "vcodec": "vp9", "acodec": "none", "protocol": "https", "url": "https://cdn.example/60_vp9"},
            {"format_id": "251", "vcodec": "none", "acodec": "opus", "abr": 128,
             "protocol": "https", "url": "https://cdn.example/a"},
        ],
    }
    rfps = D.pick_yt_streams(fps_info, p_4k_av1)
    check("P1-6 1080p60 8000kbps VP9 赢过 1080p30 1500kbps AV1",
          rfps["video_url"] == "https://cdn.example/60_vp9", rfps.get("vdesc"))

    # P1-11: 无独立音轨时有声 360p muxed 赢过无声 1080p；AAC 128 赢过 Opus 50
    no_aud_info = {
        "title": "No Separate Audio",
        "formats": [
            {"format_id": "303", "width": 1920, "height": 1080, "fps": 60, "vbr": 3000,
             "vcodec": "vp9", "acodec": "none", "protocol": "https", "url": "https://cdn.example/silent1080"},
            {"format_id": "18", "width": 640, "height": 360, "fps": 30, "tbr": 500,
             "vcodec": "avc1", "acodec": "mp4a", "protocol": "https", "url": "https://cdn.example/muxed360"},
        ],
    }
    rna = D.pick_yt_streams(no_aud_info, p_4k_av1)
    check("P1-11 无独立音轨时优先有声 muxed 流",
          rna["video_url"] == "https://cdn.example/muxed360" and rna["audio_url"] is None)

    low_opus_info = {
        "title": "Opus 50 vs AAC 128",
        "formats": [
            {"format_id": "303", "width": 1920, "height": 1080, "fps": 30, "vbr": 2000,
             "vcodec": "vp9", "acodec": "none", "protocol": "https", "url": "https://cdn.example/v"},
            {"format_id": "249", "vcodec": "none", "acodec": "opus", "abr": 50.0,
             "protocol": "https", "url": "https://cdn.example/opus50"},
            {"format_id": "140", "vcodec": "none", "acodec": "mp4a.40.2", "abr": 128.0,
             "protocol": "https", "url": "https://cdn.example/aac128"},
        ],
    }
    rlo = D.pick_yt_streams(low_opus_info, p_1080_vp9)
    check("P1-11 AAC 128kbps 赢过低码 Opus 50kbps",
          rlo["audio_url"] == "https://cdn.example/aac128", rlo.get("adesc"))

    # P2-12: 脏字段容错 + 直播回退 + 动态 ytdl-format
    dirty_info = {
        "title": "Dirty Fields",
        "formats": [
            None,
            {"format_id": "303", "width": "1920.0", "height": "1080.0", "fps": "60", "vbr": "3500.5",
             "vcodec": "vp9", "acodec": "none", "protocol": "https", "url": "https://cdn.example/dirty_ok"},
            {"format_id": "251", "vcodec": "none", "acodec": "opus", "abr": "130.2",
             "protocol": "https", "url": "https://cdn.example/dirty_a"},
        ],
    }
    rdirty = D.pick_yt_streams(dirty_info, p_1080_vp9)
    check("P2-12 脏字符串数字与 None 元素容错不崩",
          rdirty["video_url"] == "https://cdn.example/dirty_ok", str(rdirty))

    r_live = D.pick_yt_streams({"title": "Live", "is_live": True, "formats": info["formats"]}, p_4k_av1)
    check("直播流自动回退 ytdl_hook", r_live["fallback_ytdl"] is True)

    # 老卡真实码率反转：VP9 3290kbps + VP9.2 HDR10 6691kbps + H.264 SDR 3558kbps → 老卡必须锁 H.264
    old_gpu_inversion_info = {
        "title": "Old GPU VP9/HDR Inversion",
        "formats": [
            {"format_id": "303", "width": 1920, "height": 1080, "fps": 60, "vbr": 3290,
             "dynamic_range": "SDR", "vcodec": "vp9", "acodec": "none",
             "protocol": "https", "url": "https://cdn.example/inv_vp9"},
            {"format_id": "335", "width": 1920, "height": 1080, "fps": 60, "vbr": 6691,
             "dynamic_range": "HDR10", "vcodec": "vp9.2", "acodec": "none",
             "protocol": "https", "url": "https://cdn.example/inv_vp92_hdr"},
            {"format_id": "299", "width": 1920, "height": 1080, "fps": 60, "vbr": 3558,
             "dynamic_range": "SDR", "vcodec": "avc1.64002a", "acodec": "none",
             "protocol": "https", "url": "https://cdn.example/inv_avc"},
            {"format_id": "251", "vcodec": "none", "acodec": "opus", "abr": 128,
             "protocol": "https", "url": "https://cdn.example/a"},
        ],
    }
    r_inv = D.pick_yt_streams(old_gpu_inversion_info, p_1080_avc)
    check("老卡真实码率反转场景必选 H.264（绝不选 VP9/VP9.2 HDR）",
          r_inv["video_url"] == "https://cdn.example/inv_avc", r_inv.get("vdesc"))

    # 老卡分辨率下限保护：AVC 仅剩 360p (itag18) 而 VP9 有 1080p 时，放开不把老卡锁死在 360p
    old_gpu_360_only_info = {
        "title": "Old GPU AVC 360p Only Fallback",
        "formats": [
            {"format_id": "18", "width": 640, "height": 360, "fps": 30, "tbr": 500,
             "vcodec": "avc1.42001E", "acodec": "mp4a.40.2",
             "protocol": "https", "url": "https://cdn.example/avc_360"},
            {"format_id": "303", "width": 1920, "height": 1080, "fps": 60, "vbr": 3200,
             "vcodec": "vp9", "acodec": "none",
             "protocol": "https", "url": "https://cdn.example/vp9_1080"},
            {"format_id": "251", "vcodec": "none", "acodec": "opus", "abr": 128,
             "protocol": "https", "url": "https://cdn.example/a"},
        ],
    }
    r_360_guard = D.pick_yt_streams(old_gpu_360_only_info, p_1080_avc)
    check("老卡场景 AVC 仅剩 360p 且 VP9 有 1080p 时放开不锁死 360p",
          r_360_guard["video_url"] == "https://cdn.example/vp9_1080", r_360_guard.get("vdesc"))

    fmt_1080 = D.build_ytdl_format(p_1080_avc)
    check("1080p 老卡 ytdl-format 使用长边包围盒 [width<=1920][height<=1920] 且优先 avc1 排除 av01/vp9",
          "[width<=1920][height<=1920]" in fmt_1080
          and "vcodec^=avc1" in fmt_1080
          and "vcodec!^=av01" in fmt_1080
          and "vcodec!^=vp9" in fmt_1080,
          fmt_1080)

    fmt_vp9 = D.build_ytdl_format(p_2k_vp9)
    check("2K VP9 设备 ytdl-format 使用长边包围盒 [width<=2560][height<=2560] 且排除 av01",
          "[width<=2560][height<=2560]" in fmt_vp9 and "vcodec!^=av01" in fmt_vp9, fmt_vp9)

    fmt_4k = D.build_ytdl_format(p_4k_av1)
    check("4K AV1 设备 ytdl-format 使用长边包围盒 [width<=3840][height<=3840]",
          "[width<=3840][height<=3840]" in fmt_4k and "vcodec^=av01" in fmt_4k, fmt_4k)

    print("\n=== 4. 本机真实设备探测验证 ===")
    prof = D.detect_device_profile(force_refresh=True)
    print(f"  本机画像: {prof['summary']} | GPUs={prof['gpus']}")
    check("本机分辨率、刷新率与上限有效",
          prof["width"] > 0 and prof["refresh_hz"] > 0 and prof["max_height"] in (1080, 1440, 2160))

    print(f"\n总结: {PASSED} passed, {FAILED} failed")
    sys.exit(0 if FAILED == 0 else 1)


if __name__ == "__main__":
    main()

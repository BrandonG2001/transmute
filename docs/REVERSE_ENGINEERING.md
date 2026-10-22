# Reverse-engineering notes: Any Video Converter

These notes record what was found in the installed Any Video Converter and how the
Rust code maps onto it. Each claim is tagged with its evidence type:

* **[static]**: read from the shipped files (strings, XML, Ghidra decompilation);
* **[log]**: seen in AVC's own runtime log from earlier real conversions;
* **[test]**: checked by running the bundled tools during this work;
* **[inferred]**: a reasoned guess that was not directly observed.

Tools used: REA (Reverse-Engineer-Anything) with Ghidra 12.1.4 as the
decompiler, plus small Python scripts to decode UTF-16 string constants.

---

## 1. Installation layout [static]

`C:\Program Files (x86)\Anvsoft\Any Video Converter\`

| Item | What it is |
|------|------------|
| `AVCFree.exe` | Main GUI (MFC 10/14 + DuiLib `duilib_u.dll`), 32-bit |
| `avctranscode.dll` | Builds FFmpeg command lines; also contains FFmpeg 4.2 fftools code. PDB name `avctranscode.pdb` |
| `avcdownloader.dll` | yt-dlp wrapper (`CCmdYoutubeDL`, `CYoutubeDLOpts`) |
| `AVCBurnFree.dll` | DVD/AVCHD authoring (`CDVDAuthorXML`, `CMPlexOpts`, `CSpumuxOpts`) |
| `avceditor.dll`, `avcdrm.dll`, `ParseDVD.dll`, `StarBurn.dll`, `WnASPI32.dll`, `findSector.dll` | Editor, DRM/recorder, DVD parsing, disc burning |
| `avcodec-58.dll` ... `swscale-5.dll` | FFmpeg 4.2 shared libraries |
| `WinSparkle.dll` | Auto-update |
| `gnu\` | `ffmpeg.exe` (4.2.1), `ffprobe.exe`, `ffplay.exe`, `yt-dlp.exe`, `mac.exe` (Monkey's Audio), `dvdauthor.exe`, `mplex.exe`, `spumux.exe`, `genisoimage.exe`, `mpv\`, `frei0r-1\` |
| `data\profiles.xml` | **The profile catalog**: 14 categories, 35 groups, 216 profiles |
| `data\html5_embed_video.htpl` | HTML template for the "HTML5 Embed Video" group |
| `lang\*.ini`, `skins\` | Translations, DuiLib layouts and images |
| `template\` | DVD menu templates |

User data: `%APPDATA%\Anvsoft\Any Video Converter\` (`avc.log`, `histroy_v3.db`
[sic], `customprops.json`) and `%APPDATA%\Anvsoft\Common\` (an auto-updated
`yt-dlp.exe` and the `Youtube\` download cache).

FFmpeg configure line (embedded in avctranscode.dll): `--enable-gpl --enable-nonfree
--enable-libfdk-aac --enable-libx264 --enable-libx265 --enable-libxvid
--enable-amf --enable-nvenc --enable-libmfx ...` This is why AVC can use
`libfdk_aac`, `libxvid`, and the GPU encoders.

## 2. profiles.xml [static]

The format is documented in `src/profile.rs`. Points worth knowing:

* Settings are child elements of `<video>`, `<audio>`, `<pic>`, and each carries
  `name` (label), `visible`, `editable`, `readonly`, `validchar`, `maxchar`.
* `<value default="1">` marks the default. When nothing is marked, the first value
  is assumed **[inferred]**.
* `<qualities>` holds High/Low quick presets; `<limits>` holds caps keyed by a
  setting *label* (e.g. `depend="Video Codec" value="mpeg4"`).
* `<command type="transcode" name="ffmpeg" output="mpeg4"/>` is the only command
  type used. `output` names a flavour such as `mpeg4`, `avi`, `avc_ps3`, `mp3`,
  `dvd`. Mapping to FFmpeg `-f`: `cmdline::muxer_for_output`.
* Codec names are AVC's own (`x264`, `xvid`, `WMA 9.2`, `libaac_fdk`,
  `Original`). Mapping: `encoders.rs`.

## 3. Command-line builder in avctranscode.dll [static]

Ghidra addresses use image base `0x10000000`. Strings are wide (UTF-16LE), so
short constants such as `xvid`, `-ar`, `%sk` were decoded from `.rdata` with a
small script.

### FUN_1005bd80: input stage
* Always adds `-noautorotate`.
* DVD sources: `-f dvdnav -dvd-device "%s" [-chapter %d[-%d]] [-angle %d]`,
  `-probesize 50M -analyzeduration 100M`. **Not ported** (DVD input).
* `-map 0:%d` for the chosen video/audio streams; external audio track →
  `-map 0:%d -map 1:0`; subtitle stream copy → `-map 0:%d -c:s copy`.
* Volume: `-af volume=%0.2f` (per-file gain ≠ 1.0) or `-af volume=%ddB` (global boost).
* Global options singleton `DAT_100b64c8`: threads (`-threads %d`),
  `aac_low` as the default AAC profile, `-aq %d`, `-mp3vol %d`,
  `-compression_level %d`.
* `HDMV` sources with fps < 1000 → `-r %.3f`. **Not ported.**
* Codec `x264` or `mpeg2video` → `-pix_fmt` (log shows `yuv420p`).

### FUN_1005d6a0: edit filters → `filters::push_edit_filters`
* `crop=%d:%d:%d:%d` (w:h:x:y) when the crop rectangle differs from the source.
* Flip/rotate: `hflip`, `vflip`, `transpose=1` × N, ordered by a flag. The strings
  sit together at 0x100a45ec..0x100a4610; which flag offset maps to which flip is
  **[inferred]**.
* `eq=brightness=v/100`, `eq=contrast=(v+100)/100`,
  `eq=saturation=(v+100)*1.5/100` (exact formulas).
* Effects from `avcedit.dll!GetEffectCmd`. **Not ported.**

### FUN_1005d980: fit to output size → `filters::push_fit_filters`
* Parses the profile size `WxH` and gets the source size from the media object.
* Rotated 90/270°: `scale=(srcH*tH/srcW):tH`, then crop or pad the width.
* Otherwise uses four global flags (dwords `0x8c..0x8f`): keep-width,
  keep-height, exact-frame (pad/crop), align-to-16. Neither keep flag → stretch.
* Pad/crop offsets are centred: `(big - small) / 2`.

### FUN_1005e4e0: output stage → `cmdline::build_video`
* `-aspect 16:9` / `4:3` (compares the setting with `16/9`, `4/3`).
* `-movflags faststart` (option dword `0x97`).
* `-ar`, `-ac`, `-r` (when framerate is not `Auto`).
* Audio: `aac` → `-c:a libfdk_aac -b:a %sk -profile:a <aac_low>`;
  `ac3` → `-c:a ac3 -b:a %sk` (+ `-f avi`); `mp3` → `-c:a libmp3lame -b:a %sk`.
* Video: `xvid` → `libxvid`; `mpeg4` → `mpeg4` (`-b:v %sk`, `-threads`);
  `x264` → FUN_1006b6d0; `x265` → `libx265 -crf` / `hevc_nvenc` / `hevc_amf` / `hevc_qsv`.
* GPU HEVC options mirror the H.264 ones below.
* 2-pass: copies the option object, adds `-passlogfile "%s"` and `-pass %d` to
  both copies, and uses `-an` for pass 1. Both runs use the same output path.

### FUN_1006b6d0: H.264 → `cmdline::push_video_codec`
Priority: NVENC → AMF → QSV (only if `_IsQsvAvailable`) → libx264.

| Encoder | Constant quality set | Otherwise |
|---------|---------------------|-----------|
| `libx264` | `-crf N` (forces 1 pass) | `-b:v Nk`; 2-pass with neither set → `-b:v <source kbps>k` |
| `h264_nvenc` | `-rc vbr_hq -cq N -qmin N -qmax N` | `-b:v Nk` |
| `h264_amf` | `-rc cqp -qp_p N -qp_i N -qp_b N` | `-b:v Nk` |
| `h264_qsv` | `-global_quality N` | `-b:v Nk`, then `-pix_fmt` |

Then optional `-x264opts`, `-threads`, and `-profile:v baseline|main|high`
(profiles.xml `h264_profile` = 66/77/100). GPU paths force 1 pass.

## 4. Ground truth from avc.log [log]

The log records every command. Paths are replaced with `<path>`:

```text
ffmpeg.exe -noautorotate -i <in> -t <sec> -map 0:0 -map 0:1 -pix_fmt yuv420p -y -vf "scale=1920:800[1];[1]pad=1920:800:0:0"
           -ar 44100 -ac 2 -c:a libfdk_aac -b:a 128k -profile:a aac_low -c:v h264_amf -rc cqp -qp_p 22 -qp_i 22 -qp_b 22
           -threads 0 -profile:v high <out>
ffmpeg.exe -noautorotate [-ss <sec>] -i <in> -t <sec> -y -vn -c:a libmp3lame -ab 320k -ar 48000 -ac 2  -f mp3 <out>
ffmpeg.exe -noautorotate -i <in> -t <sec> -y -vn -c:a flac -ar 48000 -ac 2 <out>
ffmpeg.exe -noautorotate -i <in> -t <sec> -y -vn -c:a libvorbis -f ogg -b:a 128k -ar 44100 -ac 2 <out>
ffmpeg.exe -y -f concat -safe 0 -i <list> -c copy <out>                     (merge)
ffmpeg.exe -i <in> -y -scodec ass <out.ass>                                 (subtitle extraction before burning)
-vf "subtitles='C\:\/Users\/...\/x.ass'[1];[1]scale=1920:800[2];[2]pad=1920:800:0:0"
```

Other log lines: `EnumSystemVideoCards`, `IsNvencAvailable`,
`check_component_available` (AMF via `amfrt32.dll`), `IsQsvAvailable`, and
yt-dlp self-updates from `update.any-video-converter.com`.

## 5. Downloader (avcdownloader.dll) [static]

Strings: `yt-dlp.exe`, `--no-check-certificate`, `--ffmpeg-location`, `--proxy`,
`--username`, `--password`, `--write-thumbnail`, `--all-subs`, `--audio-format`,
the output template `%s\%%(extractor)s-%%(id)s-%%(autonumber)s.%%(ext)s`, and the
result regex `\[ffmpeg\]\s+Destination:\s+(.*)`. Ported in `src/downloader.rs`.

## 6. Differences found by testing [test]

* **2-pass with `-f null NUL` crashes the bundled FFmpeg.** Pass 1 stops on
  "non monotonically increasing dts" with the null muxer, and pass 2 then
  crashes libx264 (exit `0xC0000005`). Writing pass 1 to the real output file
  (what AVC does) works. This is reflected in `cmdline.rs`.
* **AMF on this machine:** the bundled 32-bit FFmpeg now fails with
  `DLL amfrt32.dll failed to open`, although avc.log (2023) shows AMF working
  then. A driver update most likely removed the 32-bit runtime. `--ffmpeg <64-bit build>`
  works around it.

## 7. Intentional deviations

* Commands are run as argv vectors, not `cmd.exe /c "<string>"`.
* `-t` is only passed for real trims (AVC always passes the probed duration).
* Computed scale dimensions are rounded down to even numbers.
* Existing outputs are kept by default (`name (1).ext`); use `--overwrite`.
* Progress is parsed from FFmpeg's stderr status line rather than AVC's internal callbacks.

* FFmpeg: a current standalone/portable FFmpeg is preferred over AVC's bundled
  32-bit 4.2.1 (see `src/install.rs`). Tested with the gyan.dev 2026-10-15 git build
  on every profile family (MP4/x264, NVENC, QSV, 2-pass, DVD, AVCHD, MPEG-1/2, AVI,
  WMV, MOV, ASF, MKV, M2TS, WebM, OGV, GIF, and all 14 audio profiles).
* NVENC: `-rc vbr -cq N -qmin N -qmax N -b:v 0` instead of AVC's `-rc vbr_hq ...`.
  Current FFmpeg rejects `vbr_hq` ("Unable to parse rc option value"); `vbr` works in
  both old and new versions.
* AAC: builds without `libfdk_aac` (most, including gyan.dev's) fall back to FFmpeg's
  native `aac` encoder, with no `-profile:a aac_low`.

## 8. Open questions / not recovered

* The audio-only builder and the generic (WMV/FLV/MPEG-2/VP8/...) video branches
  were not decompiled; their shapes come from the log or are **[inferred]**.
* Labels for the global option flags (dwords `0x7d..0x97`) in the Options dialog.
* Meaning of `this+0x1434` ("Yes"/"No" comparisons near the `-an` logic) is
  ambiguous in the decompile. The code uses the obvious semantics of "Disable Audio".
* DVD/AVCHD authoring, the HTML5 embed page, the recorder, and DRM were out of scope.

## 9. Redoing the analysis

1. Open `avctranscode.dll` with REA (`open_binary`, provider `ghidra`).
2. `search_strings` for `-crf`, `libx264`, `scale=%d:%d`, then `xrefs` and
   `resolve_containing_procedure` to find the builders listed above.
3. `procedure_pseudo_code` on each function. Decode short `DAT_...` wide-string
   constants by mapping the VA to a file offset through the PE section table.
4. Compare against `%APPDATA%\Anvsoft\Any Video Converter\avc.log`.

# third_party

Binaries that are **not** committed to this repository, but are needed at runtime.

## ffmpeg/bin

The video decoder is loaded at runtime with `libloading` from this directory:

| File | Purpose |
|---|---|
| `avutil-61.dll` | required by `avcodec` |
| `avcodec-63.dll` | H.264 decoder |

`avformat-63.dll` and `swresample-7.dll` are not used yet (they will be needed for audio
playback). All four ship with the official scrcpy Windows release.

### How to populate it

Copy the four `*.dll` files from a scrcpy Windows release into `third_party/ffmpeg/bin/`:

```powershell
# scrcpy-win64-v5.0.1 extracted somewhere, for example on the Desktop
Copy-Item "C:\Users\<you>\Desktop\scrcpy-win64-v5.0.1\av*.dll" third_party\ffmpeg\bin\
Copy-Item "C:\Users\<you>\Desktop\scrcpy-win64-v5.0.1\swresample-*.dll" third_party\ffmpeg\bin\
```

Or point the client at a directory of your choice:

```powershell
$env:RUSTDROID_FFMPEG_DIR = "C:\path\to\ffmpeg\bin"
```

## License note

FFmpeg is licensed under the LGPL/GPL depending on the build. The DLLs are not
redistributed by this repository; they are user-supplied. Any future release bundling them
must include the matching FFmpeg license text and a written offer for the corresponding
source, as required by that license.

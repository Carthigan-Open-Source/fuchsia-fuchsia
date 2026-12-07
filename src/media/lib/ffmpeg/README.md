[FFMpeg prebuilts]

This target uses prebuilt artifacts for the ffmpeg library which are downloaded
via CIPD.  To update these, identify a version of these artifacts from the
builder bot at
[https://ci.chromium.org/p/fuchsia/builders/luci.fuchsia.ci/ffmpeg](https://ci.chromium.org/p/fuchsia/builders/luci.fuchsia.ci/ffmpeg)
and update the `git_revision:...` tag in `//manifests/prebuilts`. If the new
revision adds or removes prebuilt variants, building `//src/media/lib/ffmpeg`
will fail in `:verify_prebuilt_variants` with instructions to refresh
`//build/prebuilt/third_party/ffmpeg/prebuilt_variants.golden.json` in the same
CL (no `.gn`/`.gni` edits are needed; keep the raw unformatted bytes).

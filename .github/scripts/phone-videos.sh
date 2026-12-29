#!/usr/bin/env bash
# Run only on a fresh CI emulator. Test the phone UI with two local clips.
set -euo pipefail
mkdir -p phone-check
export PATH="$ANDROID_HOME/platform-tools:$ANDROID_HOME/emulator:$ANDROID_HOME/cmdline-tools/latest/bin:$PATH"
export ANDROID_SERIAL=emulator-5554
adb start-server
emulator -avd phone -port 5554 -no-window -gpu swiftshader -no-audio -no-snapshot -no-boot-anim -camera-back none >phone-check/emulator.log 2>&1 &
emu=$!
cleanup() {
    timeout 10 adb logcat -d -t 900 >phone-check/device.log || true
    tail -30 phone-check/emulator.log
    kill "$emu" || true
}
trap cleanup EXIT
for i in {1..70}; do
    kill -0 "$emu" || exit 1
    if [ "$(timeout 2 adb shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" = 1 ]; then break; fi
    sleep 2
done
test "$i" -lt 70 || { echo "Emulator boot timed out"; exit 1; }
adb shell input keyevent KEYCODE_WAKEUP
adb shell wm dismiss-keyguard
# Wait for the launcher to be ready before resizing the guest display.
sleep 12
adb shell wm size 720x1280
adb shell wm density 320
sleep 5
adb install android/dist/Resumo-Beta-android-x86_64.apk
pkg=org.resumo.app.beta
adb shell pm grant "$pkg" android.permission.POST_NOTIFICATIONS
for item in Movies/Episode.mp4 DCIM/Camera/Sunset.mp4; do
    adb shell mkdir -p "/sdcard/$(dirname "$item")"
    adb push sample.mp4 "/sdcard/$item"
    adb shell am broadcast -a android.intent.action.MEDIA_SCANNER_SCAN_FILE -d "file:///storage/emulated/0/$item"
    sleep 2
done
adb shell content query --uri content://media/external/video/media --projection _id:_display_name
# Query Android's resolver exactly as a file manager can, including a
# MIME-only query before it grants access to the chosen content URI.
view=android.intent.action.VIEW
handlers() {
    adb shell cmd package query-activities --components -a "$view" "$@" | tee -a phone-check/handlers.txt
}
expect_player() {
    handlers "$@" | grep -F "$pkg/"
}
expect_player -t video/mp4
expect_player -t 'video/*' -d content://com.example.files/42
expect_player -t video/x-matroska -d file:///sdcard/Movies/clip.mkv
expect_player -t video/mp4 -d http://127.0.0.1:8080/stream
expect_player -t application/octet-stream -d content://com.example.files/Film.2026.mp4
expect_player -d file:///sdcard/Movies/clip.mkv
if handlers -d content://com.example.files/report.pdf -t application/pdf | grep -F "$pkg/"; then exit 1; fi
if handlers -d https://example.org/ | grep -F "$pkg/"; then exit 1; fi
launch() {
    adb shell cmd package query-activities --components -a android.intent.action.MAIN -c android.intent.category.LAUNCHER -p "$pkg" | grep -F "$pkg/org.resumo.app.PlayerActivity"
    adb shell am start -W -n "$pkg/org.resumo.app.PlayerActivity"
    sleep 5
    # A slow first boot can leave a Pixel Launcher dialog in front of
    # NativeActivity. Dismiss only that launcher dialog on the CI device.
    if adb shell dumpsys window windows | grep 'mCurrentFocus' | grep -Ei 'nexuslauncher|Pixel Launcher'; then
        adb shell input tap 260 640
        sleep 3
    fi
    # Use the empty playlist's Add files button in portrait.
    adb shell input tap 360 960
    sleep 3
}
shot() {
    adb exec-out screencap -p > "phone-check/$1.png"
    adb shell pidof "$pkg"
}
launch
shot denied
adb shell input tap 205 508
sleep 2
shot permission
# Accept the Android 14 dialog in place. Killing the Activity during
# the request can leave the emulator with a temporary partial grant.
adb shell input tap 360 755
sleep 5
adb shell cmd appops get "$pkg" READ_MEDIA_VIDEO
shot videos
# At 720x1280 the first row starts below the search field at y=365.
adb shell input swipe 280 435 280 435 1100
sleep 1
adb shell input tap 280 602
sleep 1
shot selection
adb shell input tap 148 1140
sleep 5
shot playing
adb shell dumpsys media_session > phone-check/session.txt
# The synthetic clip has no audio. On devices without a media
# session for silent video, verify the test pattern on screen.
if ! grep -E 'Sunset|Episode' phone-check/session.txt; then
    python - <<'PYTHON'
import imageio_ffmpeg, subprocess
frame = subprocess.check_output([imageio_ffmpeg.get_ffmpeg_exe(), "-loglevel", "error",
    "-i", "phone-check/playing.png", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
# Both thumbnails combined cover under 31k pixels.
assert sum(max(rgb) - min(rgb) > 130 for rgb in zip(*[iter(frame)] * 3)) > 60000, "No playing video"
PYTHON
fi

# Open a video from a stopped process and another in the same running task.
open_video() {
    local id
    id=$(adb shell content query --uri content://media/external/video/media --projection _id:_display_name |
        sed -n "s/.*_id=\([0-9]*\), _display_name=$1.mp4.*/\1/p")
    test -n "$id"
    adb shell am start -W -a "$view" -d "content://media/external/video/media/$id" -t video/mp4 -p "$pkg"
    for attempt in {1..15}; do
        sleep 1
        adb shell dumpsys media_session > "phone-check/session-$1.txt"
        if grep -F "description=$1," "phone-check/session-$1.txt" && grep -F 'state=PLAYING' "phone-check/session-$1.txt"; then
            sleep 2
            shot "view-$1"
            return 0
        fi
    done
    shot "failed-$1"
    return 1
}
adb shell am force-stop "$pkg"
open_video Episode
player_pid=$(adb shell pidof "$pkg")
open_video Sunset
test "$player_pid" = "$(adb shell pidof "$pkg")"

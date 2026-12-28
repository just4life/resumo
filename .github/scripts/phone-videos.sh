#!/usr/bin/env bash
# Run only on a fresh CI emulator. Test the phone UI with two local clips.
set -euo pipefail
mkdir -p phone-check
export PATH="$ANDROID_HOME/platform-tools:$ANDROID_HOME/emulator:$ANDROID_HOME/cmdline-tools/latest/bin:$PATH"
sudo setfacl -m u:"$USER":rw /dev/kvm
image='system-images;android-34;google_apis;x86_64'
sdkmanager 'emulator' "$image" >/dev/null
echo no | avdmanager create avd --force -n phone -k "$image" --device pixel_4
emulator -avd phone -no-window -gpu swiftshader_indirect -no-audio -no-snapshot -no-boot-anim -camera-back none >phone-check/emulator.log 2>&1 &
emu=$!
trap 'adb logcat -d -t 600 >phone-check/device.log || true; kill "$emu" || true' EXIT
sudo apt-get -qq update
sudo apt-get -qq install --no-install-recommends -y ffmpeg >/dev/null
ffmpeg -loglevel error -f lavfi -i testsrc2=size=320x180:rate=12 -t 30 -c:v libx264 -preset ultrafast sample.mp4
timeout 180 adb wait-for-device
for i in {1..120}; do
    if [ "$(adb shell getprop sys.boot_completed | tr -d '\r')" = 1 ]; then break; fi
    sleep 2
done
adb shell wm size 720x1280
adb shell wm density 320
adb shell input keyevent 82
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
launch() {
    adb shell am start -W -n "$pkg/android.app.NativeActivity"
    sleep 5
    adb shell input tap 360 230
    sleep 3
}
shot() {
    adb exec-out screencap -p > "phone-check/$1.png"
    adb shell pidof "$pkg"
}
launch
shot denied
adb shell am force-stop "$pkg"
adb shell pm grant "$pkg" android.permission.READ_MEDIA_VIDEO
launch
shot videos
adb shell input tap 265 360
sleep 5
shot playing
adb shell dumpsys media_session > phone-check/session.txt
grep -E 'Sunset|Episode' phone-check/session.txt

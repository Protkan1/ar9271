#!/bin/bash
# Writes a screenshot of the icon and its menu to the log, as text.
AR9271_DEMO=1 cargo +stable build --locked --target-dir target/demo
target/demo/debug/ar9271 icon &
sleep 8
screencapture -x icon.png
wide=$(sips -g pixelWidth icon.png | awk '/pixelWidth/ { print $2 }')
sips --cropToHeightWidth 420 900 --cropOffset 0 $((wide - 900)) icon.png > /dev/null
sips -s format jpeg -s formatOptions 60 icon.png --out icon.jpg > /dev/null
echo "IMAGE $(base64 -i icon.jpg | tr -d '\n')"
kill %1

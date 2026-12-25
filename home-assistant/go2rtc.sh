#!/bin/sh
# Replace the address with the one of this host in the local network.
exec go2rtc -config /config/go2rtc.yaml -config "{
  api: {listen: '127.0.0.1:1984'},
  rtsp: {listen: '127.0.0.1:8554'},
  webrtc: {listen: ':18555', candidates: ['192.168.1.10:18555']}
}"

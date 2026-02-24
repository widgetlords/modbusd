#!/usr/bin/env bash

if [ $1 = 'amd64' ]; then
	echo 'x86_64-unknown-linux-musl'
elif [ $1 = 'arm' ]; then
	echo 'armv7-unknown-linux-musleabihf'
elif [ $1 = 'arm64' ]; then
	echo 'aarch64-unknown-linux-musl'
fi
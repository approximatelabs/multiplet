#!/bin/sh
set -eu
# Runs inside a disposable image-preparation guest VM during image build.
mkdir -p /opt/fleet-task
printf '%s\n' 'prepared worker image' > /opt/fleet-task/prepared.txt

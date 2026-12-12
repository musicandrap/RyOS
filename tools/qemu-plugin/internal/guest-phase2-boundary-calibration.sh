#!/bin/sh
set -e

echo "#### OS COMP TEST GROUP START buildstorm-glibc ####"
echo "BOUNDARY_CALIBRATION_PRE"
# This line deliberately mentions the marker without being an exact marker.
# It proves that the plugin does not open the measured window on a lookalike,
# without mixing fork/pipe/wait semantics into boundary calibration.
echo "BOUNDARY_LOOKALIKE BUILDSTORM_BEGIN mode=multi"
echo "BOUNDARY_LOOKALIKE_DONE"
echo "BUILDSTORM_BEGIN mode=multi"
echo "BOUNDARY_MARKER_WINDOW_DONE"
echo "BUILDSTORM_COMPILE mode=multi ok=true elapsed_s=0.01 cores=8 bytes=500000 arch=loongarch64"
echo "BOUNDARY_CALIBRATION_DONE"
echo "#### OS COMP TEST GROUP END buildstorm-glibc ####"
# The host stops QEMU as soon as it observes CALIBRATION_DONE.  Stay inside
# ash without invoking any applet, fork, wait, pipe, filesystem, or timer path:
# boundary calibration must test only stdout write(2) marker recognition.
while :; do
    :
done

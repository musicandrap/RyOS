#!/bin/sh
set -eu

# Warm-image preparation measures only BuildStorm's untimed host-tool build.
# CAgent has already been validated independently and would contaminate the
# Phase1 instruction baseline with unrelated LLM and filesystem activity.
echo "#### OS COMP TEST GROUP START cagent-glibc ####"
echo "CAGENT_SKIPPED phase1-warm"
echo "#### OS COMP TEST GROUP END cagent-glibc ####"

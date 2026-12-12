if [ -f /glibc/cagent_testcode.sh ]; then
    echo "[AUTOTEST] RUN CAgent"
    (
        cd /glibc || exit 126
        /bin/bash cagent_testcode.sh
    )
    echo "[AUTOTEST] END CAgent rc=$?"
else
    echo "[AUTOTEST] SKIP CAgent: missing"
fi

if [ -f /glibc/buildstorm_testcode.sh ] && [ -x /glibc/busybox ]; then
    echo "[AUTOTEST] RUN BuildStorm"
    (
        cd /glibc || exit 126
        ./busybox sh buildstorm_testcode.sh
    )
    echo "[AUTOTEST] END BuildStorm rc=$?"
else
    echo "[AUTOTEST] SKIP BuildStorm: missing"
fi

echo "autotest finish"
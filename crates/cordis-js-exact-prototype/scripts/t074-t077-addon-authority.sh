# Each provenance profile selects one exact SHA-256. Historical remains the default.
# See docs/prototypes/t074-t077-addon-provenance.md for the rebuild inputs.
case ${CORDIS_T074_T077_ADDON_AUTHORITY-historical} in
  historical)
    expected_addon_sha256=e50fcd72bb37a2020b4e42ca5efd59a8ece224ba23ca7a63ca61534dd5f90705
    ;;
  pinned-source-rebuild)
    expected_addon_sha256=6a71a8b16800fca0033298e2ef17b8e3053680ebd070c40bb0968e82ed3b3227
    ;;
  *)
    echo 'unknown T074–T077 addon authority' >&2
    exit 2
    ;;
esac

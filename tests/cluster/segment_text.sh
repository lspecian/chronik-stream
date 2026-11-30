# Source this: seg_text FILE... prints the bytes of raw archive segments as
# stored before compression, so tests can grep them for record markers.
#
# Three formats: plain (up to v2.19.2); "CHRNKZ1\n" then one zstd frame (up to
# v2.20.11); "CHRNKC1\n", a 4-byte little-endian index length L, the index,
# then the chunks, each a zstd frame (zstd decodes concatenated frames).
# Grepping a compressed file finds nothing, which reads exactly like "the
# record is not archived". WAL files (.log) are passed through unchanged.
seg_text() {
  local f magic len
  for f in "$@"; do
    [ -f "$f" ] || continue
    magic=$(head -c 8 "$f")
    if [ "$magic" = "CHRNKZ1" ]; then
      tail -c +9 "$f" | zstd -dcq 2>/dev/null
    elif [ "$magic" = "CHRNKC1" ]; then
      len=$(od -An -t u4 -j 8 -N 4 "$f" | tr -d ' ')
      tail -c +$((13 + len)) "$f" | zstd -dcq 2>/dev/null
    else
      cat "$f"
    fi
  done
}

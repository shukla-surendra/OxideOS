#!/bin/bash
# Fetch and build NetSurf (https://www.netsurf-browser.org/) for OxideOS.
#
# NetSurf is GPL v2 and OxideOS has its own license, so no NetSurf source is
# kept in this repository: this script downloads the official release archives, checks
# their SHA-256, applies the small port in this directory and links a static
# musl executable, ../bin/netsurf.elf.
#
# Needs: x86_64-linux-musl-gcc, a host C compiler with libpng + zlib,
# pkg-config, flex, bison, gperf, perl, python3, curl, and the DejaVu fonts
# (NETSURF_FONTS=folder if they are not found).
set -euo pipefail
# Flags of an OxideOS make that runs this script (-rR) are not for these builds.
unset MAKEFLAGS MFLAGS GNUMAKEFLAGS MAKELEVEL MAKEOVERRIDES
HERE=$(cd "$(dirname "$0")" && pwd)
B=$HERE/build
SRC=$B/src INST=$B/inst DL=$B/dl LOG=$B/log
NS=$SRC/netsurf-all-3.11
HOST=x86_64-linux-musl
JOBS=${JOBS:-4}
OPT="-O2 -fno-pie -g0 -DNDEBUG"
mkdir -p "$SRC" "$INST/include" "$INST/lib/pkgconfig" "$DL" "$LOG"

command -v $HOST-gcc >/dev/null || { echo "netsurf: $HOST-gcc not found"; exit 1; }

sha() { if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1; }
fetch() { # url sha256 dirname
    local f=$DL/$(basename "$1")
    [ -f "$f" ] || { echo "  FETCH $1"; curl -fsSL --retry 2 -o "$f.part" "$1"; mv "$f.part" "$f"; }
    [ "$(sha "$f")" = "$2" ] || { echo "netsurf: checksum mismatch: $f"; exit 1; }
    [ -d "$SRC/$3" ] || { mkdir -p "$SRC/$3.tmp"; tar xf "$f" -C "$SRC/$3.tmp" --strip-components=1; mv "$SRC/$3.tmp" "$SRC/$3"; }
}
step() { # name function: run once, output to a log
    [ -f "$B/.done-$1" ] && return 0
    echo "  BUILD $1"
    local rc=0
    set +e; ( set -e; "$2" ) >"$LOG/$1.log" 2>&1; rc=$?; set -e # `||` would switch -e off inside
    [ $rc = 0 ] || { tail -15 "$LOG/$1.log"; echo "netsurf: $1 failed, see $LOG/$1.log"; exit 1; }
    touch "$B/.done-$1"
}

[ -f "$HERE/../oxide-net/certs/ca-roots.der" ] || python3 "$HERE/../oxide-net/certs/update-roots.py"
fetch https://download.netsurf-browser.org/netsurf/releases/source-full/netsurf-all-3.11.tar.gz 4dea880ff3c2f698bfd62c982b259340f9abcd7f67e6c8eb2b32c61f71644b7b netsurf-all-3.11
fetch https://zlib.net/fossils/zlib-1.3.1.tar.gz 9a93b2b7dfdac77ceba5a558a580e74667dd6fede4585b91eefb60f03b72df23 zlib
fetch https://download.sourceforge.net/libpng/libpng-1.6.44.tar.gz 8c25a7792099a0089fa1cc76c94260d0bb3f1ec52b93671b572f8bb61577b732 libpng
fetch https://www.ijg.org/files/jpegsrc.v9f.tar.gz 04705c110cb2469caa79fb71fba3d7bf834914706e9641a4589485c1f832565b jpeg
fetch https://github.com/Mbed-TLS/mbedtls/releases/download/mbedtls-3.6.2/mbedtls-3.6.2.tar.bz2 8b54fb9bcf4d5a7078028e0520acddefb7900b3e66fec7f7175bb5b7d85ccdca mbedtls

cross() { env CC=$HOST-gcc AR=$HOST-ar RANLIB=$HOST-ranlib CFLAGS="$OPT" "$@"; }

build_zlib() {
    cd "$SRC/zlib"
    cross ./configure --static --prefix="$INST"
    # configure picks Apple's libtool as the archiver on macOS.
    make -j"$JOBS" libz.a AR=$HOST-ar ARFLAGS=rc
    cp libz.a "$INST/lib/"; cp zlib.h zconf.h "$INST/include/"; cp zlib.pc "$INST/lib/pkgconfig/"
}
build_png() {
    cd "$SRC/libpng"
    cross ./configure --host=$HOST --disable-shared --enable-static --disable-tools --disable-tests \
        --prefix="$INST" CPPFLAGS="-I$INST/include" LDFLAGS="-L$INST/lib"
    make -j"$JOBS" libpng16.la
    make install
}
build_jpeg() {
    cd "$SRC/jpeg"
    cross ./configure --host=$HOST --disable-shared --enable-static --prefix="$INST"
    make -j"$JOBS" libjpeg.la
    cp .libs/libjpeg.a "$INST/lib/"
    cp jpeglib.h jerror.h jmorecfg.h jconfig.h "$INST/include/"; cp libjpeg.pc "$INST/lib/pkgconfig/"
}
build_mbedtls() {
    cd "$SRC/mbedtls"
    # Random numbers come from mbedtls_hardware_poll() in oxide_fetch.c.
    make -j"$JOBS" -C library static CC=$HOST-gcc AR=$HOST-ar RL=$HOST-ranlib \
        CFLAGS="$OPT -DMBEDTLS_NO_PLATFORM_ENTROPY -DMBEDTLS_ENTROPY_HARDWARE_ALT"
    cp library/libmbed*.a "$INST/lib/"; cp -R include/mbedtls include/psa "$INST/include/"
}
nslib() { # directory host
    env -u CFLAGS make -C "$NS/$1" install HOST="$2" BUILD_CC=cc PREFIX="$INST" DESTDIR= \
        NSSHARED="$NS/buildsystem" WARNFLAGS="-w" OPTCFLAGS="$3" COMPONENT_TYPE="$4" Q=
}
old_bison() { # macOS ships bison 2.3, which has no %code blocks
    cd "$NS/nsgenbind/src"
    [ -f nsgenbind-ltype.h ] && return 0
    perl -0pi -e 's/%code requires \{\n(.*?)\n\}\n\n%initial/$t=$1;"%{\n#include \"nsgenbind-ltype.h\"\n%}\n\n%initial"/se;
                  s/%code \{\n(.*?)\n\}\n\n(%parse.*?%union\s*\{.*?\n\}\n)/$2\n%{\n$1\n%}\n/s;
                  $t =~ s/^#ifndef YYLTYPE.*?^#endif\n//ms;
                  open(F,">nsgenbind-ltype.h");
                  print F "#ifndef NSGENBIND_LTYPE_H\n#define NSGENBIND_LTYPE_H\n$t\n#define YYLTYPE YYLTYPE\n#define YYLTYPE_IS_DECLARED 1\n#define YYLTYPE_IS_TRIVIAL 1\n#endif\n"; close F' nsgenbind-parser.y
    perl -pi -e 's/^(#include "nsgenbind-parser.h")/#include "nsgenbind-ltype.h"\n$1/' nsgenbind-lexer.l
}
build_nslibs() {
    # The build system looks for tools with /bin/which, which only some systems have.
    sed -i.orig 's,/bin/which ,command -v ,' "$NS/buildsystem/makefiles/Makefile.tools"
    export PATH=$PATH:$INST/bin PKG_CONFIG_LIBDIR=$INST/lib/pkgconfig
    make -C "$NS/buildsystem" install PREFIX="$INST"
    cp "$HERE/oxide_surface.c" "$NS/libnsfb/src/surface/oxide.c"; cp "$HERE/oxide_sys.h" "$NS/libnsfb/src/"
    sed -i.orig 's/:= surface.c ram.c$/:= surface.c ram.c oxide.c/' "$NS/libnsfb/src/surface/Makefile"
    # libdom reads SVG through expat's interface; miniexpat.c provides it.
    $HOST-gcc $OPT -c "$HERE/miniexpat.c" -o "$B/miniexpat.o"
    $HOST-ar rcs "$INST/lib/libexpat.a" "$B/miniexpat.o"; cp "$HERE/expat.h" "$INST/include/"
    printf 'Name: expat\nDescription: XML parser\nVersion: 2\nLibs: -L%s/lib -lexpat\nCflags: -I%s/include\n' \
        "$INST" "$INST" > "$INST/lib/pkgconfig/expat.pc"
    for l in libwapcaplet libparserutils libcss libhubbub libdom libnsbmp libnsgif \
             librosprite libnsutils libutf8proc libnspsl libsvgtiny libnsfb; do
        nslib $l $HOST "$OPT" lib-static
    done
    case $(bison --version | head -1) in *" 2."*) old_bison ;; esac
    nslib nsgenbind "$(cc -dumpmachine)" -O1 binary
}


# The DejaVu fonts (free licence) come from the build machine.
find_fonts() {
    for d in "${NETSURF_FONTS:-}" /usr/share/fonts/truetype/dejavu /usr/share/fonts/dejavu \
             /usr/share/fonts/TTF /Applications/LibreOffice.app/Contents/Resources/fonts/truetype \
             /Library/Fonts "$HOME/Library/Fonts"; do
        [ -n "$d" ] && [ -f "$d/DejaVuSans.ttf" ] && [ -f "$d/DejaVuSerif-Bold.ttf" ] &&
            [ -f "$d/DejaVuSansMono-Bold.ttf" ] && { echo "$d"; return; }
    done
    echo "netsurf: DejaVu fonts not found; set NETSURF_FONTS to the folder with the .ttf files" >&2
    return 1
}
blobs() { # assembly file with the files that are linked into the program
    local fonts=$1 res=$NS/netsurf/frontends/framebuffer/res i=0 table=""
    echo '.section .note.GNU-stack,"",@progbits'
    echo '.section .rodata'
    blob() { printf '.balign 16\n.globl %s, %s_end\n%s: .incbin "%s"\n%s_end: .byte 0\n' "$1" "$1" "$1" "$2" "$1"; }
    blob oxide_font_sans "$fonts/DejaVuSans.ttf"
    blob oxide_font_sans_bold "$fonts/DejaVuSans-Bold.ttf"
    blob oxide_font_serif "$fonts/DejaVuSerif.ttf"
    blob oxide_font_serif_bold "$fonts/DejaVuSerif-Bold.ttf"
    blob oxide_font_mono "$fonts/DejaVuSansMono.ttf"
    blob oxide_font_mono_bold "$fonts/DejaVuSansMono-Bold.ttf"
    blob oxide_ca_roots "$HERE/../oxide-net/certs/ca-roots.der"
    for f in Messages adblock.css credits.html default.css favicon.png internal.css licence.html \
             netsurf.png quirks.css welcome.html; do
        local src=$res/$f
        [ "$f" = Messages ] && src=$res/en/Messages
        [ "$f" = welcome.html ] && src=$HERE/welcome.html
        blob "oxide_file_$i" "$src"
        printf 'oxide_name_%s: .asciz "%s"\n' $i "$f"
        table="$table.quad oxide_name_$i, oxide_file_$i, oxide_file_${i}_end
"
        i=$((i + 1))
    done
    printf '.balign 16\n.globl oxide_files\noxide_files:\n%s.quad 0, 0, 0\n' "$table"
}
build_netsurf() {
    local fonts; fonts=$(find_fonts)
    cd "$NS/netsurf"
    [ -d "$B/orig" ] || { mkdir -p "$B/orig"; tar xf "$DL/netsurf-all-3.11.tar.gz" -C "$B/orig" --strip-components=2 netsurf-all-3.11/netsurf; }
    # Always patch pristine copies, so that this step can be repeated.
    local fb=frontends/framebuffer
    for f in content/fetch.c content/handlers/image/svg.c utils/config.h $fb/gui.c $fb/fbtk/event.c $fb/fbtk/text.c $fb/clipboard.c $fb/framebuffer.c $fb/Makefile; do cp "$B/orig/$f" "$f"; done
    python3 -I "$HERE/patch.py" .
    cp "$HERE/oxide_font.c" $fb/font_freetype.c; cp "$HERE/oxide_font.h" $fb/font_freetype.h
    cp "$HERE"/oxide_{fetch,main,path}.c $fb/; cp "$HERE"/oxide_{fetch,path,sys}.h $fb/
    # font_freetype.c needs no FreeType any more.
    printf 'Name: freetype2\nDescription: none\nVersion: 26\nLibs:\nCflags:\n' > "$INST/lib/pkgconfig/freetype2.pc"
    cat > Makefile.config <<END
override NETSURF_USE_CURL := NO
override NETSURF_USE_OPENSSL := NO
override NETSURF_USE_NSLOG := NO
override NETSURF_USE_JPEGXL := NO
override NETSURF_USE_WEBP := NO
override NETSURF_USE_DUKTAPE := YES
override NETSURF_FB_FONTLIB := freetype
override NETSURF_FB_FRONTEND := ram
override NETSURF_FB_RESPATH := /tmp/netsurf
override NETSURF_FB_FONTPATH := /tmp/netsurf
CFLAGS += -fno-pie -I$INST/include -w
LDFLAGS += -static -no-pie -L$INST/lib -Wl,-Ttext-segment=0x40000000 $B/blobs.o -lmbedtls -lmbedx509 -lmbedcrypto
END
    local png_c="" png_l="-lpng"
    if command -v libpng-config >/dev/null; then png_c=$(libpng-config --cflags); png_l=$(libpng-config --ldflags); fi
    mk() { env -u CFLAGS PATH="$PATH:$INST/bin" PKG_CONFIG_LIBDIR="$INST/lib/pkgconfig" PKG_CONFIG_PATH= \
        make TARGET=framebuffer HOST=$HOST CC=$HOST-gcc AR=$HOST-ar BUILD_CC=cc PKG_CONFIG="pkg-config --static" \
             NSGENBIND="$INST/bin/nsgenbind" BUILD_LIBPNG_CFLAGS="$png_c" BUILD_LIBPNG_LDFLAGS="$png_l" "$@"; }
    # The link step writes link.d with "echo -n", which not every sh has.
    rm -f nsfb build/$HOST-framebuffer/deps/link.d
    mk messages 2>/dev/null || mk $fb/res/en/Messages
    blobs "$fonts" > "$B/blobs.S"
    $HOST-gcc -c "$B/blobs.S" -o "$B/blobs.o"
    mk -j"$JOBS"
    $HOST-strip -o "$HERE/../bin/netsurf.elf" nsfb
}

# These files of the port are part of the libraries.
for f in oxide_surface.c oxide_sys.h miniexpat.c expat.h; do
    if [ "$HERE/$f" -nt "$B/.done-nslibs" ]; then rm -f "$B/.done-nslibs" "$B/.done-netsurf"; fi
done

step zlib build_zlib
step png build_png
step jpeg build_jpeg & J1=$!
step mbedtls build_mbedtls & J2=$!
step nslibs build_nslibs & J3=$!
wait $J1; wait $J2; wait $J3
# Built again whenever one of the port's files is newer than the program.
OUT=$HERE/../bin/netsurf.elf
[ -f "$OUT" ] && [ -z "$(find "$HERE" -maxdepth 1 -type f -newer "$OUT")" ] || rm -f "$B/.done-netsurf"
step netsurf build_netsurf

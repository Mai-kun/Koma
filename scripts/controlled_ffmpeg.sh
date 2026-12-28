#!/usr/bin/env bash
# Run under Git for Windows bash from the checkout, after controlled_native.py.
set -euo pipefail
export LC_ALL=C
prefix=$(cd "$1" && pwd)
mode=$2
export PATH="$prefix/usr/bin:$prefix/llvm/bin:/usr/bin"
export PKG_CONFIG_LIBDIR="$prefix/ucrt64/lib/pkgconfig"
unset PKG_CONFIG_PATH CFLAGS CXXFLAGS CPPFLAGS LDFLAGS INCLUDE LIB
src="$prefix/source/FFmpeg-fc652537fd46691a7f29c9dcd2de4aaca45cec6f"
mkdir -p "$prefix/build-$mode"
cd "$prefix/build-$mode"
case "$mode" in
    playback)
        options=(--disable-programs --disable-avfilter --disable-avdevice
            --enable-protocol=file --enable-demuxer=yuv4mpegpipe)
        ;;
    tools)
        options=(--disable-ffplay --enable-ffmpeg --enable-ffprobe --enable-indev=lavfi
            --enable-decoder=wrapped_avframe --enable-demuxer=pcm_s16le,pcm_f32le
            --enable-protocol=file,pipe,fd --enable-libopenh264 --enable-libkvazaar
            --enable-libvpx --enable-libaom --enable-libass --enable-libopus
            --enable-libmp3lame --enable-libvorbis --enable-ffnvcodec --enable-nvenc
            --enable-muxer=mp4,mov,ipod,matroska,webm,ogg,opus,mp3,flac,wav,srt,webvtt,null,rawvideo,pcm_s16le,pcm_f32le,ffmetadata,framehash,framemd5,image2,image2pipe
            --enable-encoder=libopenh264,libkvazaar,libvpx_vp9,libaom_av1,h264_nvenc,hevc_nvenc,av1_nvenc,mpeg4,ffv1,flac,aac,libopus,libmp3lame,libvorbis,movtext,srt,subrip,webvtt,wrapped_avframe,pcm_s16le,pcm_f32le,rawvideo,png
            --enable-filter=scale,crop,format,trim,setpts,settb,setparams,setsar,setdar,transpose,hflip,vflip,geq,lutrgb,subtitles,atrim,asetpts,asettb,aresample,asetrate,apad,aformat,anull,null,testsrc,testsrc2,color,sine,aevalsrc,select,fps,anullsrc,showinfo,ashowinfo,split,asplit,buffer,buffersink,abuffer,abuffersink
            --enable-bsf=aac_adtstoasc,h264_mp4toannexb,hevc_mp4toannexb,vp9_superframe,av1_metadata)
        ;;
    *) exit 2 ;;
esac
x86_64-w64-mingw32-clang --version
nasm -v
pkgconf --version
make --version
pkgconf --modversion dav1d zlib
args=(
    --prefix="/koma/$mode" --arch=x86_64 --target-os=mingw32 --enable-cross-compile
    --cross-prefix=x86_64-w64-mingw32- --cc=x86_64-w64-mingw32-clang
    --cxx=x86_64-w64-mingw32-clang++ --pkg-config=pkgconf
    --disable-static --enable-shared --disable-autodetect --disable-network
    --disable-debug --disable-doc --disable-everything --disable-pthreads
    --enable-w32threads --enable-d3d11va --enable-libdav1d --enable-zlib
    '--enable-hwaccel=*_d3d11va,*_d3d11va2'
    --enable-demuxer=mov,matroska,avi,mpegts,mpegps,mpegvideo,m4v,flv,ogg,asf,mp3,aac,flac,wav,aiff,caf,h264,hevc,av1,obu,ivf,ac3,eac3,dts,ffmetadata,concat,srt,ass,webvtt,rawvideo,f32le,s16le,image2,image2pipe
    '--enable-decoder=h264,hevc,vp8,vp9,av1,libdav1d,mpeg1video,mpeg2video,mpeg4,mjpeg,ffv1,rawvideo,prores,dvvideo,h263,h263i,flv,vp6,vp6f,vp6a,theora,wmv1,wmv2,wmv3,vc1,msmpeg4v1,msmpeg4v2,msmpeg4v3,aac,aac_latm,ac3,eac3,opus,vorbis,flac,alac,mp3float,mp2,mp1,dca,truehd,mlp,wmav1,wmav2,wmapro,wmalossless,amrnb,amrwb,adpcm_*,pcm_*,ass,ssa,srt,subrip,text,movtext,webvtt,png,alac,v210,utvideo,dirac,dnxhd,indeo*,huffyuv,ffvhuff,apng,vc1image,cinepak,wmv3image'
    --enable-parser=h264,hevc,vp8,vp9,av1,mjpeg,mpegvideo,mpeg4video,h263,vc1,ffv1,prores,aac,aac_latm,ac3,dca,mpegaudio,flac,opus,vorbis,mlp,amr
    --enable-bsf=extract_extradata,vp9_superframe_split,av1_frame_merge
    --extra-cflags=-I../ucrt64/include --extra-ldflags=-L../ucrt64/lib
    "${options[@]}"
)
printf '%s\n' "${args[@]}" > configure.args
bash "$src/configure" "${args[@]}"
for component in H264_D3D11VA H264_D3D11VA2 HEVC_D3D11VA HEVC_D3D11VA2; do
    grep -q "^#define CONFIG_${component}_HWACCEL 1" config_components.h || exit 1
done
# __FILE__ in FFmpeg diagnostics must not disclose the checkout or runner path.
cc="x86_64-w64-mingw32-clang -ffile-prefix-map=$(cygpath -m "$prefix")=koma-native"
make CC="$cc" -j"${CMAKE_BUILD_PARALLEL_LEVEL:-${CARGO_BUILD_JOBS:-4}}" install DESTDIR="$PWD/stage"

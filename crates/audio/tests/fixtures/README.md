# Fixtures

## `fragmented.m4a`

Un MP4 fragmentado (fMP4): `ftyp`, `moov` con `mvex`, y después pares `moof`/`mdat`. Es el
formato que manda YouTube para el audio (itag 140, AAC-LC).

Se generó con ffmpeg (un tono de 440 Hz, sin derechos de autor):

```text
ffmpeg -f lavfi -i sine=frequency=440:duration=2 -c:a aac -b:a 64k \
    -movflags frag_keyframe+empty_moov+default_base_moof fragmented.m4a
```

`empty_moov` deja la duración en cero, así que después se corrigieron los campos de duración
de `mvhd` y `mdhd` a 2 s (88200 muestras a 44100 Hz). Nada más se tocó.

## Formatos de audio (lossless, hi-res y comunes)

Archivos locales cortos, generados con ffmpeg 9 (`aevalsrc` genera las señales: sin derechos de
autor). La mayoría guarda un *chirp*: un seno que sube de tono (canal izquierdo: 300 Hz más 400 Hz
por segundo) mientras el derecho baja (900 Hz menos 400 Hz por segundo). El tono dice de qué parte
de la pista sale el audio, y así las pruebas de salto detectan una desviación de décimas de segundo.
Duran 1 s.

| Archivo | Formato | Tasa | Bits | Canales | Tamaño |
| --- | --- | --- | --- | --- | --- |
| `chirp_16_44.flac` | FLAC | 44,1 kHz | 16 | 2 | 47 KB |
| `tone_24_96.flac` | FLAC | 96 kHz | 24 | 2 (440 Hz y 660 Hz, a -46 dBFS) | 78 KB |
| `chirp_16_8k.wav` | WAV PCM | 8 kHz | 16 | 1 | 16 KB |
| `chirp_24_8k.wav` | WAV PCM | 8 kHz | 24 | 1 | 24 KB |
| `chirp_16_8k.aiff` | AIFF PCM | 8 kHz | 16 | 1 | 16 KB |
| `chirp_16_44_alac.m4a` | ALAC en MP4 | 44,1 kHz | 16 | 2 | 63 KB |
| `chirp_44.mp3` | MP3 (LAME, 96 kbps) | 44,1 kHz | - | 2 | 13 KB |
| `chirp_44.ogg` | Ogg Vorbis (96 kbps) | 44,1 kHz | - | 2 | 9 KB |

Las de 8 kHz ejercitan el resampleo (suben a 44,1 kHz) y los 24 bits de PCM; el FLAC de 96 kHz,
los 24 bits y el resampleo hacia abajo. Para regenerarlos (`L` y `R` son las expresiones del
chirp; `S` la tasa):

```text
L='0.5*sin(2*PI*(300*t+200*t*t))'; R='0.4*sin(2*PI*(900*t-200*t*t))'
ffmpeg -f lavfi -i "aevalsrc=$L|$R:d=1:s=44100:channel_layout=stereo" -ar 44100 -c:a flac -sample_fmt s16 chirp_16_44.flac
ffmpeg -f lavfi -i "aevalsrc=$L|$R:d=1:s=44100:channel_layout=stereo" -ar 44100 -c:a alac -sample_fmt s16p chirp_16_44_alac.m4a
ffmpeg -f lavfi -i "aevalsrc=$L|$R:d=1:s=44100:channel_layout=stereo" -ar 44100 -c:a libmp3lame -b:a 96k chirp_44.mp3
ffmpeg -f lavfi -i "aevalsrc=$L|$R:d=1:s=44100:channel_layout=stereo" -ar 44100 -c:a vorbis -strict -2 -b:a 96k chirp_44.ogg
ffmpeg -f lavfi -i "aevalsrc=$L:d=1:s=8000" -ar 8000 -ac 1 -c:a pcm_s16le chirp_16_8k.wav
ffmpeg -f lavfi -i "aevalsrc=$L:d=1:s=8000" -ar 8000 -ac 1 -c:a pcm_s24le chirp_24_8k.wav
ffmpeg -f lavfi -i "aevalsrc=$L:d=1:s=8000" -ar 8000 -ac 1 -c:a pcm_s16be chirp_16_8k.aiff
ffmpeg -f lavfi -i "aevalsrc=0.005*sin(2*PI*440*t)|0.005*sin(2*PI*660*t):d=1:s=96000:channel_layout=stereo" \
    -ar 96000 -c:a flac -compression_level 12 -sample_fmt s32 -bits_per_raw_sample 24 tone_24_96.flac
```

El Ogg salió del codificador `vorbis` nativo de ffmpeg (experimental, hay que pasar `-strict -2`):
este ffmpeg no trae libvorbis.

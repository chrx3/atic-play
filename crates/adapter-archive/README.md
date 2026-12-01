# Adaptador Internet Archive

Adaptador externo de ejemplo para Atic Play: trae música del
[Internet Archive](https://archive.org) (conciertos en vivo, discos de 78 rpm,
netlabels y audio de dominio público). Sirve a la vez como música útil desde el
primer día y como referencia de cómo escribe un adaptador un tercero: depende
solo de `serde`, `serde_json` y `ureq`, habla JSON-RPC 2.0 por stdio y lee su
configuración solo de sus argumentos del manifiesto, `ATIC_DATA_DIR` y el protocolo.

## Qué implementa

- `initialize`, `catalog.home`, `catalog.search`, `catalog.suggestions`,
  `catalog.album`, `catalog.artist`, `catalog.upNext`, `catalog.lookupIsrc`
  (siempre nulo: no hay ISRC), `audio.resolve` y `auth.status` (siempre con
  sesión: no hay login).
- Un ítem de archive.org es un álbum; cada grupo de archivos de audio del mismo
  tema es una canción (`{identifier}/{tema}`). En la resolución gana el archivo
  original preferido: FLAC > WAV > Ogg/Opus > M4A > MP3 VBR > MP3 (los derivados
  `*_64kb` y las miniaturas o torrents nunca se eligen).
- La licencia (`licenseurl`) se muestra como sufijo en títulos y álbumes cuando
  es Creative Commons (p. ej. `Mi canción [CC BY-NC-ND 3.0]`).
- Inicio con cuatro estantes: «Conciertos en vivo», «Discos de 78 rpm»,
  «Netlabels» y «Dominio público», ordenados por descargas.

## Qué queda fuera

- Sin `auth.*` (no hay cuentas), sin `lyrics.get` (archive.org no ofrece
  letras), sin biblioteca, historial ni escritura (`1006`), sin
  `catalog.playlist` (`1006`) y sin `catalog.lookupIsrc` con datos (nulo).
- La preferencia de calidad de `audio.resolve` se acepta, pero archive.org
  sirve sus archivos originales: siempre suena la mejor copia disponible.

## Compilar

```bash
export CARGO_TARGET_DIR=/Users/chrstsg/dev/atic-play/target
cargo build -j 4 -p play-adapter-archive
```

## Probar

```bash
export CARGO_TARGET_DIR=/Users/chrstsg/dev/atic-play/target
cargo test -j 4 -p play-adapter-archive
cargo clippy -j 4 -p play-adapter-archive --all-targets
```

Los tests no tocan la red: usan fixtures recortadas de respuestas reales
(`tests/fixtures/`) y un servidor HTTP falso en `127.0.0.1` para la prueba de
integración con el host. Hay un test de solo lectura contra el archive.org real
(marcado `#[ignore]`):

```bash
cargo test -j 4 -p play-adapter-archive -- --ignored
```

## Instalar en Atic Play

1. Compila en release y crea la carpeta del adaptador junto a tus ajustes
   (p. ej. `~/Library/Application Support/atic-play/providers/archive/`).
2. Copia ahí el binario y este `provider.json`.
3. Calcula el hash real del binario y escríbelo en el manifiesto:
   ```bash
   ./make-manifest.sh /ruta/a/play-adapter-archive
   ```
4. Abre Atic Play › Fuentes de música: aparece «Internet Archive». El diálogo
   de consentimiento muestra que es código de un tercero, el hash sha256 y los
   hosts de red declarados (`archive.org`); revísalo y apruébalo. Si el binario
   cambia, la aprobación caduca y hay que aprobar de nuevo.
5. Sin aprobación, el adaptador nunca se ejecuta: Atic Play solo lee el
   manifiesto.

El adaptador solo habla con `archive.org` (búsqueda, metadatos, descargas que
redireccionan a `*.us.archive.org`) y guarda cachés efímeros solo en su
`ATIC_DATA_DIR`. Todo lo que registra va a stderr; por stdout solo viaja el
protocolo.

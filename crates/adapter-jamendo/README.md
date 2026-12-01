# Adaptador Jamendo

Adaptador externo de ejemplo para Atic Play: trae música con licencias Creative
Commons de [Jamendo](https://www.jamendo.com) con la
[API v3.0](https://developer.jamendo.com/v3.0). Sirve a la vez como música útil
desde el primer día y como referencia de cómo escribe un adaptador un tercero:
depende solo de `serde`, `serde_json` y `ureq`, habla JSON-RPC 2.0 por stdio y
lee su configuración solo de sus argumentos del manifiesto, `ATIC_DATA_DIR` y el
protocolo.

> No se distribuye ningún `client_id`: cada usuario registra el suyo gratis en
> https://devportal.jamendo.com y lo introduce en el login guiado.

## Qué implementa

- `auth.*` con un único campo secreto `client_id` (`auth.status` dice si falta;
  `auth.startLogin` pide el campo con la explicación y el enlace de registro;
  `auth.submitField` lo valida con una petición real y lo guarda en
  `ATIC_DATA_DIR/jamendo.json` con permisos `0600` y escritura atómica;
  `auth.logout` lo borra).
- `initialize`, `catalog.search` (pistas, álbumes, artistas y listas),
  `catalog.home` («Populares esta semana», «Nuevos lanzamientos» y por género),
  `catalog.album`, `catalog.artist`, `catalog.playlist`,
  `catalog.upNext` (la pista más pistas similares), `catalog.lookupIsrc`
  (siempre nulo: no hay ISRC), `audio.resolve` y `lyrics.get` (con
  `include=lyrics` de la API).
- En la resolución, la preferencia `lossless`/`hi_res` usa la descarga `flac`
  cuando la pista la permite (`audiodownload_allowed`); si no, `mp32` (y `mp31`
  para `low`). La licencia CC de cada pista se muestra como sufijo en el título
  (p. ej. `Mi canción [CC BY-NC-SA 3.0]`).
- Los errores de la API se mapean al protocolo: client id ausente o inválido
  `1001`, límite de tasa `1003`, red `1004` e interno con mensaje en español
  `1008`.

## Qué queda fuera

- Sin biblioteca, historial, cuenta ni escritura: Jamendo requeriría OAuth2 de
  usuario y este ejemplo solo usa `client_id` de app (`1006`).
- Los ids de Jamendo son numéricos como texto (`"1234"`); no llevan `:`.
- Los hosts de audio e imágenes declarados son los documentados en la API
  (`api.jamendo.com`, `storage.jamendo.com`, `usercontent.jamendo.com`): si la
  API devuelve audio desde otro `*.jamendo.com`, hay que agregarlo al
  manifiesto y aprobar de nuevo (ver «No verificado» en el informe de entrega).

## Compilar

```bash
export CARGO_TARGET_DIR=/Users/chrstsg/dev/atic-play/target
cargo build -j 4 -p play-adapter-jamendo
```

## Probar

```bash
export CARGO_TARGET_DIR=/Users/chrstsg/dev/atic-play/target
cargo test -j 4 -p play-adapter-jamendo
cargo clippy -j 4 -p play-adapter-jamendo --all-targets
```

Los tests no tocan la red: usan fixtures con la forma documentada de la API
(`tests/fixtures/`) y un servidor HTTP falso en `127.0.0.1` para la prueba de
integración con el host (login, búsqueda, resolución con `Range` y apagado
limpio). Hay un test de solo lectura contra la API real (marcado `#[ignore]`;
necesita tu propio id):

```bash
JAMENDO_CLIENT_ID=tu_id cargo test -j 4 -p play-adapter-jamendo -- --ignored
```

## Instalar en Atic Play

1. Compila en release y crea la carpeta del adaptador junto a tus ajustes
   (p. ej. `~/Library/Application Support/atic-play/providers/jamendo/`).
2. Copia ahí el binario y este `provider.json`.
3. Calcula el hash real del binario y escríbelo en el manifiesto:
   ```bash
   ./make-manifest.sh /ruta/a/play-adapter-jamendo
   ```
4. Abre Atic Play › Fuentes de música: aparece «Jamendo». El diálogo de
   consentimiento muestra que es código de un tercero, el hash sha256 y los
   hosts de red declarados; revísalo y apruébalo. Si el binario cambia, la
   aprobación caduca y hay que aprobar de nuevo.
5. Al primer uso pide tu Client ID (gratis en https://devportal.jamendo.com);
   queda guardado solo en la carpeta privada del adaptador con permisos `0600`
   y nunca sale de ahí (ni a registros ni a errores). Sin aprobación, el
   adaptador nunca se ejecuta: Atic Play solo lee el manifiesto.

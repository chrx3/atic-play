# Proveedores externos

Un proveedor externo es un programa aparte —de cualquier lenguaje— que Atic Play lanza como
subproceso y con el que habla **JSON-RPC 2.0 por stdio**. Así la comunidad puede escribir
adaptadores en repositorios públicos sin que el repositorio principal los incluya.

> El host es agnóstico del servicio: no sabe ni le importa qué hay detrás del adaptador.
> El adaptador gestiona su propio login y guarda sus propios tokens en su carpeta de datos;
> el host nunca ve secretos.

## Cómo funciona, en una frase

Cada adaptador vive en `<carpeta_de_adaptadores>/<provider-id>/provider.json`. Atic Play
**nunca ejecuta nada al descubrir**: solo lee los manifiestos. Ejecutar un adaptador exige tu
aprobación explícita, y la aprobación caduca si el programa cambia.

## El manifiesto (`provider.json`)

```json
{
  "providerId": "mi-servicio",
  "name": "Mi Servicio",
  "version": "1.0.0",
  "apiVersion": "1.0",
  "entry": { "command": "bin/adaptador", "args": ["--serve"] },
  "capabilities": ["catalog", "library", "stream", "write", "lyrics", "isrcLookup", "radio", "history"],
  "permissions": {
    "networkHosts": ["audio.ejemplo.org"],
    "allowLocalFileAudio": false,
    "allowBrowserOpen": true
  },
  "auth": {
    "kind": "fields",
    "loginUrl": "https://ejemplo.org/login",
    "fields": [{ "key": "codigo", "label": "Código", "secret": true }]
  },
  "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
}
```

Reglas (se validan de forma estricta, sin ejecutar nada):

- `providerId`: `[a-z0-9-]{2,32}`, y debe coincidir con el nombre de su carpeta.
- `entry.command`: ruta **relativa** a su carpeta, sin `..`, sin rutas absolutas, sin enlaces
  simbólicos que escapen; el destino debe existir y ser un archivo regular.
- `sha256`: el sha256 en hexadecimal del ejecutable, tal como está en disco.
- `capabilities`: subconjunto de las conocidas (`catalog`, `library`, `stream`, `write`,
  `lyrics`, `isrcLookup`, `radio`, `history`).
- `networkHosts`: solo nombres de anfitrión (sin esquema ni barras); son informativos para
  quien aprueba (ver «Modelo de amenazas»).
- `auth.kind`: `none`, `oauth` o `fields`. `loginUrl`, si existe, debe ser `https`.

## Transporte

- Un mensaje JSON-RPC 2.0 en UTF-8 **por línea** sobre stdin/stdout (sin saltos de línea
  dentro del mensaje). Respuesta o notificación por línea.
- `stderr` es solo texto para humanos (registros); el host guarda los últimos 64 KiB y los
  muestra en «Ver registros».
- Límites que el host aplica: mensaje ≤ **8 MiB** (uno mayor corta la conexión);
  inicio ≤ 10 estantes × 100 tarjetas; listas de canciones ≤ 500; sugerencias ≤ 8;
  URL del stream ≤ 2048 bytes.

## Ciclo de vida

1. **Descubrir**: leer manifiestos, sin ejecutar nada. Estado inicial: «inactivo, sin verificar».
2. **Pedir consentimiento**: el host muestra nombre, id, versión, ruta, hash sha256,
   capacidades y permisos, junto a la advertencia de que es **código de un tercero**.
3. **Aprobar**: se guarda `{sha256, permisos, fecha}` en un JSON de la carpeta de ajustes
   (escritura atómica). Sin aprobación no se ejecuta.
4. **Activar**: el host lanza el ejecutable con `cwd` = carpeta del adaptador y un entorno
   **limpio**: solo `PATH` mínimo, `LANG`, `ATIC_PROVIDER=1`, `NO_COLOR=1` y
   `ATIC_DATA_DIR=<carpeta privada del adaptador>`. Nada del entorno del usuario, nada de
   secretos de otros proveedores.
5. **Saludar** (`initialize`, 5 s): el host envía
   `{"host": {"apiVersion": "1.0", "maxMessageBytes": 8388608, "locale": "es-CL"}}`
   y el adaptador responde
   `{providerId, name, apiVersion, capabilities[], permissionsInUse}`.
   El `major` debe coincidir o el adaptador se marca incompatible. Luego el host envía la
   notificación `initialized`.
6. **Usar**: llamadas concurrentes por id, con un hilo lector que nunca bloquea.
7. **Caerse y volver**: un crash deja al adaptador «caído»; la siguiente llamada lo
   reinicia con espera exponencial (100 ms, 400 ms, 1,6 s…). Tras **3 fallos seguidos**
   queda desactivado hasta que lo reactives a mano.
8. **Apagar**: al soltar el host se cierra stdin, se esperan ~2 s y se mata el proceso
   (y se recoge, para no dejar huérfanos).

Si el hash del ejecutable cambia, el consentimiento **se revoca** y hay que aprobar de nuevo.
Las notificaciones del adaptador (`authChanged`, `catalogChanged`) avisan a la app de que
relea el estado o el catálogo.

## Métodos

Todos los ids que entran y salen son **nativos** (sin prefijo; el `Hub` compone
`proveedor:id`). Los tipos viajan con la forma de `play_provider::types` en camelCase.
Tiempos máximos: `initialize` 5 s, `audio.resolve` 10 s, búsquedas 15 s, resto 20 s.
Pasado el plazo, el host envía `$/cancelRequest{"id": …}`.

### Catálogo

- `catalog.home{}` → `{shelves: [{title, cards: [{kind: song|album|artist|playlist, …}]}]}`
  o el arreglo de estantes directamente. Canción:
  `{id, title, artist, album?, albumId?, durationMs?, thumbnail?, isrc?, format?}`;
  álbum: `{id, title, artist, year?, thumbnail?}`;
  artista: `{id, name, thumbnail?}`; lista: `{id, title, author?, thumbnail?}`.
- `catalog.search{query, limit}` →
  `{songs[], albums[], artists[], playlists[]}` con los mismos objetos.
- `catalog.suggestions{query}` → `{suggestions: ["…"]}` o el arreglo directamente.
- `catalog.album{albumId}` → `{album, tracks[]}`.
- `catalog.artist{artistId}` → `{artist, topSongs[], albums[]}`.
- `catalog.playlist{playlistId}` → `{tracks[]}` o el arreglo directamente.
- `catalog.upNext{trackId}` → `{tracks[]}` (empieza con la propia canción).
- `catalog.lookupIsrc{isrc}` → `{track: {…} | null}` (`null` = no la tiene, sin error).

### Audio

- `audio.resolve{trackId, quality{preference, maxBitrateKb?}}` → `StreamSource`:
  - `{"kind": "http", url, headers?[{name, value}], contentLength?, mime?, bitrate? (bps),
    codec? ("mp3"|"aac"|"flac"|"alac"|"vorbis"|"opus"|"wav"|"aiff"|…),
    sampleRate?, channels?, depth?, gainDb?, peak?}`.
    El esquema debe ser `http` o `https`. El host sondea `Range: bytes=0-0` como con
    Subsonic: sin rangos, el stream se rechaza («no permite saltar»).
  - `{"kind": "file", path, …}`: solo con `allowLocalFileAudio` aprobado; la ruta debe
    existir y canonicalizarse dentro de archivos regulares.
  - `preference` es `low|normal|high|lossless|hi_res`; `maxBitrateKb` solo viene en las
    tres primeras (96, 160, 320).

### Letras, biblioteca, historial, escritura, cuenta

- `lyrics.get{trackId}` → `{lrc: "…"}` (texto con tiempos; vacío o ausente = `NotFound`).
- `library.likedSongs{}` → `{tracks[]}`; `library.playlists{}` → arreglo o `{playlists[]}`;
  `library.albums{}` → arreglo o `{albums[]}`; `library.artists{}` → arreglo o `{artists[]}`.
- `history{}` → `{tracks[]}` (lo último primero).
- `write.setLiked{trackId, liked}` → `{}`; `write.addToPlaylist{playlistId, trackId}` → `{}`;
  `write.createPlaylist{title, trackId}` → `{playlistId}`.
- `account{}` → `{name, handle?, photo?}`.

### Autenticación (el adaptador guarda sus tokens; el host nunca los ve)

- `auth.status{}` → `{signedIn}`.
- `auth.startLogin{}` → un paso: `{"step": "openUrl", "url"}` o
  `{"step": "askField", "key", "label", "secret"}` o `{"step": "done"}`.
- `auth.submitField{key, value}` → el paso siguiente. `value` es secreto: jamás va a
  registros, `Debug` ni errores.
- `auth.logout{}` → `{}`.

`openUrl` solo llega si `allowBrowserOpen` fue aprobado; el host **no** abre el navegador:
devuelve la URL a quien llama (la app) para que la muestre.

## Errores

Además de los estándar (`-32700` a `-32602`), la aplicación usa:

| Código | Nombre | Qué hace el host |
|---|---|---|
| 1001 | `UNAUTHENTICATED` | «Falta iniciar sesión» |
| 1002 | `NOT_FOUND` | «No se encontró» |
| 1003 | `RATE_LIMITED{retryAfterMs?}` | «Demasiadas peticiones…» (reintentable) |
| 1004 | `NETWORK` | «Problema de conexión…» (reintentable) |
| 1005 | `TIMEOUT` | «Se agotó el tiempo de espera» (reintentable) |
| 1006 | `UNSUPPORTED` | «Este servicio no permite esto» |
| 1007 | `REQUEST_CANCELLED` | «Se canceló la petición» |
| 1008 | `INTERNAL{userMessageEs?}` | El mensaje en español, o «Algo salió mal…» |

Forma en el cable: `{"code": 1003, "message": "slow down", "data": {"retryAfterMs": 500}}`.

## Modelo de amenazas (léeme antes de aprobar)

- **Código de un tercero**: el adaptador es un programa aparte con su propia licencia que
  corre en tu equipo con tus permisos de usuario. Apruébalo solo si confías en su origen.
- **Sandbox del sistema (solo macOS)**: en macOS el adaptador corre con un perfil
  de Seatbelt generado desde su manifiesto (ver «Sandbox de macOS»): escritura
  confinada a su carpeta de datos, sin llavero ni `~/Library` del usuario, sin red
  si no declara hosts. Pero Seatbelt **no filtra por nombre de host** (con hosts
  declarados hay red saliente en general), no limita CPU ni memoria, y no oculta lo
  que el adaptador puede leer. En Windows y Linux no hay sandbox todavía. En todos
  los casos, la defensa principal sigue siendo no aprobar lo que no conozcas.
- **Secretos**: el host jamás inyecta cookies ni llavero de otros proveedores, no ejecuta
  JS ni descifra nada, no da acceso al FS de la app. Los tokens del adaptador viven solo
  en su `ATIC_DATA_DIR`; el host solo ve `auth.status` y el login guiado.
- **Rutas `file`**: solo con `allowLocalFileAudio`, canonicalizadas y existentes.
- **Registro**: ni URLs, ni cabeceras, ni valores de campos secretos aparecen en registros,
  `Debug` ni mensajes de error.

## Cómo escribir un adaptador (una página)

El tutorial de 10 minutos está en `docs/ADAPTER_QUICKSTART.md` y la plantilla
funcional en `docs/adapter-template/` (Python 3, solo biblioteca estándar).

1. Crea la carpeta `<provider-id>/` con tu ejecutable y `provider.json` (con el `sha256`
   real del ejecutable).
2. Lee líneas de stdin; cada una es `{"jsonrpc": "2.0", "id": N, "method": "…", "params": {…}}`.
3. Responde por stdout, una línea:
   `{"jsonrpc": "2.0", "id": N, "result": {…}}` o
   `{"jsonrpc": "2.0", "id": N, "error": {"code": 1002, "message": "…"}}`.
   Sin `id` son notificaciones (`initialized`, `$/cancelRequest`): no se responden.
4. Guarda tus tokens donde quieras dentro de `$ATIC_DATA_DIR`.
5. No imprimas secretos por stderr; ahí solo van registros humanos.

Ejemplo mínimo (pseudocódigo, cualquier lenguaje):

```
por cada línea de stdin:
  pedido = JSON(linea)
  si pedido.method == "initialize":
    responder(pedido.id, {providerId: "mi-servicio", name: "Mi Servicio",
      apiVersion: "1.0", capabilities: ["catalog", "stream"]})
  si no, si pedido.method == "catalog.search":
    canciones = buscar(pedido.params.query)
    responder(pedido.id, {songs: canciones, albums: [], artists: [], playlists: []})
  si no, si pedido.method == "audio.resolve":
    responder(pedido.id, {kind: "http", url: urlFirmada(pedido.params.trackId)})
  si no, si pedido.method es notificación ("initialized", "$/cancelRequest"):
    nada
  si no:
    responderError(pedido.id, -32601, "unknown method")
```

Probá tu adaptador con el verificador de conformidad (`play-adapter-check`,
`src/bin/adapter_check.rs`): valida el manifiesto, lanza tu adaptador con el mismo
entorno limpio y los mismos límites del host, y revisa saludo, capacidades, límites,
errores tipados, cancelación y apagado limpio. Corre también contra el binario de
demostración del crate (`play-external-demo-adapter`, `src/bin/demo_adapter.rs`);
los tests de `crates/external/tests/` cubren saludo, búsqueda, rangos, timeout,
cancelación, mensaje gigante, crash y reinicio, revocación por cambio de hash,
manifiesto malicioso, entorno limpio, stderr acotado, huérfanos, instalación,
sandbox y los adaptadores defectuosos del verificador.

## Verificador de conformidad

`play-adapter-check <carpeta-del-adaptador> [--json] [--quick]` es la herramienta
del autor: **ejecuta el adaptador** como lo haría Atic Play (mismo entorno limpio,
mismos límites y tiempos), **sin pedir consentimiento** y sin aprobar nada. Informa
en español una línea por comprobación (`OK` / `AVISO` / `FALLO`, con el motivo y el
JSON ofensor) y sale con código distinto de cero si hay FALLOS; `--json` da el
informe para CI y `--quick` omite los sondeos lentos (Range y cancelación).

## Instalación desde carpeta

`ExternalHost::install_from_dir(src, adapters_dir, overwrite)` copia
`<src>/` a `<adapters_dir>/<providerId>/` de forma atómica (directorio temporal
más renombre): valida el manifiesto estrictamente, exige que el `sha256` declarado
coincida con el ejecutable real, rechaza symlinks y rutas que escapen, **no ejecuta
ni aprueba nada**. `uninstall(provider_id)` borra la carpeta y revoca su
consentimiento.

## Sandbox de macOS (opcional)

En macOS el host envuelve al adaptador con `sandbox-exec` y un perfil de Seatbelt
generado desde tu manifiesto (`SandboxMode::Auto`, el predeterminado, cuando
`sandbox-exec` existe; `Off` lo desactiva bajo tu responsabilidad): lectura de tu
carpeta y del sistema, escritura solo en tu `ATIC_DATA_DIR` y tu temporal propio,
sin red si no declaras hosts, sin llavero ni `~/Library`. Si el adaptador no
arranca por el sandbox, el error en español sugiere desactivarlo. En Windows y
Linux todavía no hay sandbox: los permisos se muestran y se fijan en el
consentimiento, pero no se imponen.

## Limitaciones actuales

- El sandbox solo existe en macOS y no filtra por nombre de host (ver amenazas);
  tampoco limita CPU ni memoria.
- Sin resolución entre proveedores desde el adaptador (el `Hub` compone ids, el adaptador
  solo ve nativos).
- `stderr` no tiene niveles: todo lo que el adaptador imprima ahí se guarda (acotado) y se
  muestra tal cual.

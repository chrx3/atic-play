# Atic Play

Un reproductor de escritorio para YouTube Music: rápido, cómodo y liviano. Rust puro, con
[GPUI](https://crates.io/crates/gpui) y [gpui-m3](https://github.com/chrx3/gpui-m3)
(Material 3 Expressive).

Reproduce tu biblioteca, tus listas y tus me gusta sin navegador, con letras sincronizadas de
[LRCLIB](https://lrclib.net), el panel de medios del sistema («Ahora suena», teclas multimedia) y
los colores de la portada que suena.

Este repositorio es la reescritura limpia del proyecto: licencia **MIT OR Apache-2.0**, ocho
crates y ningún código de otros reproductores.

> Proyecto personal, no afiliado a Google ni a YouTube. Usa tu propia cuenta.

## Capturas

| Inicio | Letras |
|---|---|
| ![Inicio](docs/screenshots/inicio.jpg) | ![Letras](docs/screenshots/letras.jpg) |

| Reproductor | Preferencias |
|---|---|
| ![Reproductor](docs/screenshots/reproductor.jpg) | ![Preferencias](docs/screenshots/preferencias.jpg) |

| Buscar | Acerca de |
|---|---|
| ![Buscar](docs/screenshots/buscar.jpg) | ![Acerca de](docs/screenshots/acerca-de.jpg) |

## Crates

| Crate | Qué hace |
|---|---|
| `crates/ytmusic` (`play-ytmusic`) | Cliente propio de YouTube Music: inicio, búsqueda, álbum, artista, lista, radio, biblioteca y sesión. |
| `crates/audio` (`play-audio`) | Motor de audio: descarga por rangos HTTP, decodifica con Symphonia y suena con cpal. |
| `crates/lyrics` (`play-lyrics`) | Letras sincronizadas de LRCLIB y parser LRC. |
| `crates/account` (`play-account`) | Sesión de Google (almacén del sistema y ventana de login `atic-play-login`). |
| `crates/provider` (`play-provider`) | Contrato de proveedor de música, `Hub` con ids compuestos (`proveedor:id`), resolución de audio con respaldo entre proveedores, emparejamiento por ISRC o metadatos y preferencias de calidad. |
| `crates/subsonic` (`play-subsonic`) | Proveedor Subsonic / OpenSubsonic (Navidrome, Airsonic). |
| `crates/jellyfin` (`play-jellyfin`) | Proveedor Jellyfin: tu música del servidor, con portadas y letras. |
| `crates/external` (`play-external`) | Adaptadores externos: programas de terceros que traen música de otros servicios (ver `docs/ADAPTER_QUICKSTART.md`, `docs/EXTERNAL_PROVIDERS.md` y `docs/COMMUNITY_ADAPTERS.md`). |
| `crates/local` (`play-local`) | Proveedor de la biblioteca local: escanea carpetas, suena desde el disco y puede vigilarlas (`LocalLibrary::watch`, con `notify`) para reescanear solas al cambiar. |
| `crates/import` (`play-import`) | Importación de tu propia biblioteca de Spotify o Tidal (API con tu client ID o carpeta de «Download your data»), completado de ISRC con MusicBrainz y proveedor de solo lectura `ImportedProvider` («Importadas»). |
| `crates/scrobble` (`play-scrobble`) | Scrobbling a ListenBrainz y Last.fm (con cola persistente y reintentos), e importación de queridas. |
| `crates/app` (`atic-play`) | La app GPUI: riel, páginas, cola, letra, panel de medios, ajustes. Hoy usa YouTube Music como único proveedor del `Hub`. |

## Fuentes soportadas

Además de YouTube Music y tu biblioteca local, Atic Play se conecta a:

- **Jellyfin**: agrega tu servidor desde «Fuentes de música» con tu usuario y tu contraseña
  o una clave de API (recomendada). La demo pública `https://demo.jellyfin.org/stable`
  (usuario `demo`, sin contraseña) sirve para probar.
- **Adaptadores externos**: programas aparte que traen música de otros servicios. Viven en la
  carpeta `providers` junto a los ajustes, se instalan desde su carpeta, corren en macOS con
  el sandbox del sistema cuando está activo, se activan con tu aprobación explícita y nunca se
  ejecutan sin ella. Cómo escribir uno: `docs/ADAPTER_QUICKSTART.md` (tutorial de 10 minutos),
  `docs/EXTERNAL_PROVIDERS.md` (protocolo) y `docs/COMMUNITY_ADAPTERS.md` (publicar e instalar).
- **Spotify (importar, no reproducir)**: desde «Fuentes de música › Importar», con TU propio
  client ID (una app en modo desarrollo en developer.spotify.com, con la URI de redirección
  `http://127.0.0.1:51234/callback`). Copia tus playlists y tu biblioteca a este equipo
  (`imported.json` junto a los ajustes); el audio suena desde tus otras fuentes, emparejado por
  ISRC o metadatos. También lee la carpeta descomprimida de «Download your data», y completa
  los ISRC que falten con MusicBrainz (una petición por segundo).
- **Tidal (importar, no reproducir)**: desde «Fuentes de música › Tidal», con TU propio
  client ID (una app en modo desarrollo en developer.tidal.com, con la URI de redirección
  `http://127.0.0.1:51235/callback`). Importa tus playlists y favoritos; el audio no sale de
  Tidal: se reproduce desde tu biblioteca o servidores. Comparte la biblioteca «Importadas»
  con Spotify: importar reemplaza lo que haya.

## Cuentas de escucha

En Preferencias, Atic Play informa lo que suena a:

- **ListenBrainz**: con tu token (de tu perfil) y tu usuario; «Probar» lo verifica y muestra tu
  nombre.
- **Last.fm**: con la API key y el API secret de tu propia app (de last.fm/api); tu usuario y
  tu contraseña solo piden la sesión y no se guardan. Solo se cuenta lo escuchado de verdad (sin
  pausas ni saltos), con la regla de siempre: al menos la mitad de la canción o cuatro minutos
  (las de menos de 30 segundos nunca cuentan).

Cada cuenta se activa aparte y muestra su estado (`Conectado`, `Falta iniciar sesión`,
`Sin conexión (se enviará después)`, `Desactivado`). Lo que no se puede enviar espera en
`scrobble-queue.json` y sale solo. Desde cada cuenta puedes «Importar mis Me gusta», que agrega
esas canciones a «Importadas» como una lista («Queridas (Last.fm)» o
«Queridas (ListenBrainz)»). «Informar reproducciones a mi servidor» (activado) cuenta lo que
suena en tu Subsonic o Jellyfin.

## Requisitos

- **macOS 13 o más nuevo.** Con menú de app (Acerca de, Preferencias, atajos), Dock menu y
  panel de medios del sistema. (La app también compila para Windows; el panel de medios de Windows
  está sin verificar en esta rama.)
- **Xcode** y, la primera vez, el compilador de Metal que usa GPUI:
  ```bash
  xcodebuild -downloadComponent MetalToolchain
  ```
- Rust estable (edición 2024).
- Una cuenta de YouTube Music para la biblioteca; sin sesión también funciona el catálogo público.

### gpui-m3 (mientras siga en desarrollo)

La app depende de la rama `wip/migracion-mac` de [gpui-m3](https://github.com/chrx3/gpui-m3)
(el port a Mac y el campo de texto con modo secreto), que cargo descarga solo. `Cargo.lock` fija
el commit exacto. Para probar cambios locales de gpui-m3, agrega temporalmente a `crates/app/Cargo.toml`
`gpui-m3 = { path = "../gpui-m3" }` (sin subirlo). Cuando gpui-m3 publique esos cambios, la
dependencia vuelve a apuntar a su rama principal.

## Compilar y correr

```bash
cargo build -j 4 -p atic-play -p play-account   # la app y la ventana de login
cargo run -j 4 -p atic-play
```

La primera compilación tarda varios minutos (GPUI es grande). `-j 4` deja el resto del equipo
para ti.

### App de macOS

```bash
scripts/bundle-macos.sh          # compila release y crea «Atic Play.app»
open "Atic Play.app"
```

Queda en la raíz del repositorio (no se sube). Con `--debug` usa el binario de desarrollo. La
firma es ad-hoc: para llevarla a otro Mac hay que notarizarla o quitar la cuarentena
(`xattr -d com.apple.quarantine "Atic Play.app"`).

## Teclado y accesibilidad

Además de los atajos, toda la app se puede usar con el teclado: `Tab` recorre las tarjetas de las
grillas y las filas de canciones (con anillo de foco), `Enter`/`Espacio` las abre o reproduce, y
en la búsqueda `↑` `↓` mueven la sugerencia resaltada mientras `Enter` la elige. Los diálogos se
cierran con `Esc` y el campo de «nueva lista» recibe el foco al abrirse.

## Atajos

En macOS, `⌘`; en Windows y Linux, `Ctrl`. Las teclas sin modificador (`Espacio`, `←` `→`, `M`, `S`, `R`)
no actúan mientras escribes en un campo de texto.

| Tecla | Qué hace |
|---|---|
| `Espacio` | Reproducir o pausar |
| `←` / `→` | Retroceder o avanzar 5 s |
| `M` | Silenciar o activar el sonido |
| `S` / `R` | Aleatorio / Repetir (no, toda la lista, una canción) |
| `⌘←` / `⌘→` | Canción anterior / siguiente |
| `⌘↑` / `⌘↓` | Subir / bajar el volumen |
| `⌘F` | Buscar |
| `⌘L` | Me gusta |
| `⌘[` o `Alt+←` | Volver |
| `⌘/` | Ver los atajos |
| `[` / `]` | Bajar / subir la velocidad |
| `⌃⌘F` | Pantalla completa |
| `Tab` + `Enter` | Recorrer y abrir tarjetas y filas sin mouse |
| `↑` `↓` + `Enter` | Elegir una sugerencia de búsqueda |

## Reproducción

- **Sin pausas**: la siguiente canción se precarga y empalma sin cortes (activado por
  defecto, en Preferencias › Reproducción).
- **Fundido entre canciones**: de 0 a 12 s (0 = apagado), en Preferencias. No se aplica con
  velocidad distinta de 1× ni tras saltar manualmente.
- **Velocidad**: botón `1×` en la hoja «Reproduciendo» (0,5×–2×) y atajos `[` `]`; con
  «Mantener el tono» (activado) el tempo cambia sin cambiar el tono. La velocidad no se guarda:
  vuelve a 1× al abrir la app. Letras, scrobbling y progreso siguen el tiempo de la canción.
- **Ecualizador**: diez bandas (31 Hz–16 kHz), preamp, presets y margen automático, en
  Preferencias › Reproducción › Ecualizador (y botón `EQ` en «Reproduciendo»). Se oye al
  instante y se guarda.
- **Omitir silencios**: en Preferencias › Reproducción, con umbral y duración mínima. No
  recorta el inicio ni el final. El tiempo saltado sigue contando como escuchado (para el
  scrobbling y la letra, no es un salto).
- **Temporizador**: botón de luna en «Reproduciendo» (15–90 min o al terminar esta canción,
  con fundido de ~10 s y pausa). El menú de macOS no lo ofrece (se deja anotado).
- **Detalles técnicos**: pestaña «Detalles» en «Reproduciendo» (códec, salida, búfer,
  normalización, limitador, underruns, reintentos; bitrate estimado), con botón «Copiar».
  Refresca a ~2 Hz solo mientras se ve.

## Estados de revisión (desarrollo)

La app entiende estas variables de entorno para abrirse directamente en un estado y revisarlo sin
tocar el mouse:

- `ATIC_PLAY_OPEN=home|search:<texto>|suggest:<texto>|album|artist|playlist|now|lyrics|queue|library:<pestaña>|about|preferences`
- `ATIC_PLAY_SEED=<búsqueda>`: canción que siembra el reproductor en los estados `now`, `lyrics` y `queue`.
- `ATIC_PLAY_PLAY=1`: empieza a sonar al abrir uno de esos estados.
- `ATIC_PLAY_THEME=light|dark` y `ATIC_PLAY_SIZE=<ancho>x<alto>`.
- `ATIC_PLAY_SOURCE=fake` para datos de prueba; `ATIC_PLAY_ANONYMOUS=1` para no usar la sesión.
- `ATIC_PLAY_LYRICS_DEMO=1|long|longtitle|wave|plain`: con `ATIC_PLAY_OPEN=lyrics`, la letra sale de una prueba y no
  de LRCLIB, y un reloj simulado la reproduce en bucle (sin red y sin sonido): `1` es la fixture
  `sample.lrc` de `play-lyrics`, `long` una canción más larga (intro, estrofas, un renglón que se
  parte y un tramo instrumental), `longtitle` lo mismo con una canción de título, artista y álbum larguísimos y
  una insignia de calidad (para ver cómo caben los textos), `wave` líneas largas que se parten y una con
  tiempos por palabra (para mirar la ola del barrido; con `ATIC_PLAY_SLOW` el reloj demo también va lento)
  y `plain` texto sin tiempos. `ATIC_PLAY_LYRICS_AT=<segundos>` elige
  dónde empieza y `ATIC_PLAY_LYRICS_PAUSED=1` la deja en pausa.
- `ATIC_PLAY_SEED_COLOR=#rrggbb`: el color del que sale el tema, sea cual sea la portada, para ver la app con
  una portada verde, roja o azul (en claro y oscuro con `ATIC_PLAY_THEME`).
- `ATIC_PLAY_SLOW=<factor>` (2 a 20): todas las animaciones van esas veces más lentas, para mirar los
  cuadros intermedios. `M3_REDUCED=1` fuerza «Reducir movimiento».
- `ATIC_PLAY_DISPLAY=<n>|primary`: en qué monitor se abre la ventana (`n` desde 0, en el orden del
  sistema; si no existe, el principal). En una revisión (cualquiera de `ATIC_PLAY_OPEN`,
  `ATIC_PLAY_SEED`, `ATIC_PLAY_LYRICS_DEMO` o `ATIC_PLAY_SOURCE=fake`) la ventana se abre centrada en
  el **segundo** monitor si lo hay, y no usa ni guarda la posición de tu ventana. Sin esas variables
  el arranque no cambia.

## Datos y privacidad

- Ajustes y sesión de escucha (la canción, la cola, la posición, aleatorio y repetir, para seguir
  donde lo dejaste, en pausa): `settings.json` en `~/Library/Application Support/atic-play/`. El
  historial de reproducción lo guarda tu cuenta de YouTube Music, no Atic Play. La sesión de Google
  vive aparte, en su propio archivo (ver más abajo).
- Portadas para el panel del sistema y otros cachés: `~/Library/Caches/atic-play/`.
- Registros: `~/Library/Logs/atic-play/`.
- La sesión vive en un archivo privado (`0600`) en macOS; en Windows y Linux, en el llavero del
  sistema. Nunca se escribe en los registros.
- Las letras se piden a LRCLIB con el título, el artista y la duración, solo cuando abres la letra, y
  se recuerdan mientras la app está abierta. No hay telemetría.
- Si el inicio de sesión de Google no te deja entrar, la hoja de cuenta tiene «Pegar cookies a mano».

## Pruebas

```bash
cargo test -j 4 -p play-audio        # incluye tests de red locales
cargo test -j 4 --workspace
```

Las pruebas que tocan la red externa o el llavero están marcadas `#[ignore]` y se corren a mano
con `cargo test -p <crate> -- --ignored`.

## Licencia

[MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE-APACHE).

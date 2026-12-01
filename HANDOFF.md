# HANDOFF · atic-play — 2026-11-13

> **Actualización 2026-11-13:** la reescritura de `C:\dev\atic-play` ya se subió a `chrx3/atic-play` en la rama `wip/migracion-mac-reescritura` (historia independiente de `master`). El paso 1 de "Próximos pasos" ya está hecho.


> **ATENCIÓN, ANTES DE APAGAR EL WINDOWS:** el código nuevo de Atic Play **no está en GitHub**.
> Vive solo en `C:\dev\atic-play` (git inicializado, rama `master` **sin commits**, sin remoto).
> El clon del Mac `~/dev/atic-play` trae lo que hay en `chrx3/atic-play`, que es el código
> **viejo** (el de `C:\dev\ytm-player`). Hay que subir o copiar `C:\dev\atic-play` primero.

- Repo destino: `chrx3/atic-play` · Mac: `~/dev/atic-play`
- Remoto hoy: `master` = `legacy` = `a60634f` (2026-10-20, «Prepare the repository for publishing»), el código viejo (`ytm-player`). También ramas locales viejas `downloads-ui`, `robustness-ux` en `C:\dev\ytm-player`.
- Trabajo nuevo: `C:\dev\atic-play`, sin commit. No hay rama `wip`.

## En qué estaba
Reescritura desde cero (chat «atic-play», 2026-11-12) de un reproductor de YouTube Music en Rust + GPUI + gpui-m3, hecha con subagentes OpenCode. Workspace de 5 crates:
- `crates/ytmusic` (`play-ytmusic`): cliente propio de YouTube Music (búsqueda, inicio, álbum, artista, playlist, cola, URL de audio; y con cuenta: Me gusta, listas, biblioteca, historial, inicio personalizado, dar me gusta, agregar/crear lista).
- `crates/audio` (`play-audio`): descarga por rangos HTTP, decodifica fMP4 (symphonia), suena (cpal).
- `crates/lyrics` (`play-lyrics`): letras sincronizadas de LRCLIB.
- `crates/account` (`play-account`): sesión de Google en el llavero + binario `atic-play-login` (ventana de login con tao/wry).
- `crates/app` (`atic-play`): la app (riel, Biblioteca, Reproduciendo, cola, letra, atajos, panel de medios de Windows).

## Estado
- **Hecho (Windows):** compila sin warnings, pasan los tests de los 5 crates; la app abrió con la sesión del usuario y cargó inicio personalizado y Biblioteca. Arreglado el parpadeo de carátulas (caché 192 MB, no bota lo dibujado en los últimos 10 s, no reintenta 404).
- **Sin probar:** dar me gusta / agregar a lista / crear lista contra la cuenta real; teclas multimedia físicas; sesión vencida; hover y foco con Tab; espera ante 429 de LRCLIB.
- **Bugs conocidos:** la sesión de medios del sistema dice «Playing» sin nada cargado; la «galleta» del fondo salta al pausar; elipsis «…» rara en algunos anchos; letras: si ningún resultado dura parecido (±5 s) usa el más cercano (puede ser otra versión).
- **Pregunta abierta (usuario dijo «muy verde»):** el color dinámico toma el tono de la portada. Opciones: (1) teñir solo reproductor y hoja «Reproduciendo», resto neutro; (2) bajar intensidad global. Falta elegir.
- **Auditorías ya hechas:** `/impeccable` dio 9/20 (6 P1, 11 P2, 3 P3) y hubo otra con `/make-interfaces-feel-better`; sus arreglos se repartieron y aplicaron (teclado/foco, SMTC, scroll, barra a 980/800 px, caché, tema según el sistema, preferencias, «Deshacer» en Vaciar). Queda sin resolver: lectores de pantalla (GPUI 0.2.2 no expone accesibilidad) y «Artistas» de la Biblioteca salía en 0 (luego carga 30; confirmar). El informe quedó en una carpeta temporal de Windows, no migrada.

## Archivos clave
- `AGENTS.md` (reglas: código propio, `-j 4`, no commits de subagentes), `Cargo.toml` (con `[patch]` temporal)
- `crates/app/src/{main,model,player,queue,library,account,source,media_controls,settings,covers,shortcuts}.rs`
- `crates/account/src/{lib.rs,bin/atic-play-login.rs}`

## Próximos pasos
1. **En Windows, antes de irse:** en `C:\dev\atic-play` agregar remoto `chrx3/atic-play`, hacer el primer commit (sin `target/`, ya ignorado) y subirlo a una rama nueva, p. ej. `rewrite` o `wip/migracion-mac` (más seguro que el force push a `master`). Alternativa: copiar la carpeta sin `target/`.
2. En el Mac: `git fetch` y `git checkout` esa rama en `~/dev/atic-play`.
3. Cambiar el `[patch]` de `Cargo.toml`: hoy apunta a `C:/Users/Christian/OneDrive - .../gpui-m3`. En Mac usar `path = "../gpui-m3"` con `~/dev/gpui-m3` en la rama `wip/migracion-mac`, o mejor publicar gpui-m3 y quitar el `[patch]` (ver `gpui-m3.md`).
4. Compilar en Mac (`cargo build -j 4`) y portar lo de Windows (ver abajo).
5. Elegir opción de color, correr las auditorías y probar lo «sin probar».
6. Cuando esté listo: reemplazar `master` con la reescritura (el código viejo queda en `legacy`). Preguntar antes de cada push.

## Decisiones y contexto
- **Código limpio (obligatorio, en `AGENTS.md`):** licencia MIT OR Apache-2.0, todo desde cero. No leer ni copiar código de otros clientes (Echo-Music, Metrolist, InnerTune, ViMusic, NewPipe, rustypipe, yt-dlp, ytmusicapi, YouTube.js, Piped…), **ni del repo viejo `ytm-player`** (que es lo que hoy trae el clon del Mac en `master`) ni de `C:\dev\research`.
- Cuenta: usa cookies de una sesión web de Google con la API interna de YouTube Music (no oficial; riesgo bajo de que Google la marque). Si Google bloquea el login en ventana integrada, no saltarse la protección; respaldo: pegar cookies a mano. Nunca registrar cookies en logs.
- El audio sigue por la vía anónima aun con sesión.
- Subagentes: se usó la cuota OpenCode Go (`deepseek-v4.1-flash`, `minimax-m3.1-flash`); el usuario aceptó usar los modelos gratis cuando convenga.
- Pruebas que suenan: siempre con volumen 0 y verificar por estado/posición (el usuario estaba en reunión).
- Atic (la pill) ya reconoce a Atic Play por nombre en Windows (sesión SMTC `atic-play.exe`).

## Notas para macOS
- **Windows-only:** `crates/app/src/media_controls.rs` (SystemMediaTransportControls/WinRT), `settings.rs` (barra de título oscura/ícono vía `windows`/`windows-sys`); en Mac hay ramas `cfg(not(windows))` sin equivalente → portar a `MPNowPlayingInfoCenter`/`MPRemoteCommandCenter` para que Atic Mac y las teclas multimedia lo vean.
- Login: `wry` usa WebView2 en Windows y WKWebView en Mac; probar si Google permite el login ahí.
- Llavero: `keyring` 4 con `default-features = false, features = ["v1"]`; por confirmar que en Mac use el Keychain (puede faltar el backend de Apple).
- Logs/preferencias/caché: revisar rutas (`settings.json` en el directorio de datos del usuario) en `~/Library/...`.
- Atic Mac lee medios con MediaRemote desde `osascript`; verificar que detecte a Atic Play una vez publicado el Now Playing.

## Cómo integrar
No hay base ni wip comparables: es un historial nuevo. Primer commit en una rama nueva → probar en Mac → `git push origin <rama>:master --force-with-lease` solo cuando el usuario lo apruebe (el viejo queda en `legacy`).

## Mac · 2026-11-19

La reescritura ya compila y corre en el Mac (macOS 27, arm64) con la rama
`wip/migracion-mac-reescritura`.

- **gpui-m3:** el `[patch]` del `Cargo.toml` apunta a `../gpui-m3-wip`, un worktree
  de `~/dev/gpui-m3` en la rama `origin/wip/migracion-mac`
  (`git worktree add ~/dev/gpui-m3-wip origin/wip/migracion-mac`). Sigue siendo
  temporal: antes de publicar hay que quitar el `[patch]`.
- **Login:** la sesión se guarda en `session.json` (`0600`, Application Support)
  y no en el Llavero: con un binario sin firmar el Keychain pide su contraseña en
  cada recompilación. El Llavero queda solo para Windows/Linux. El archivo se
  escribe junto al nombre del servicio y del usuario (`store.rs`).
- **Cookies:** el WebView guardaba la misma cookie para `.google.com` y
  `.youtube.com`; dos valores con el mismo nombre hacían que YouTube respondiera
  401 y la sesión pareciera inválida. Se filtran por dominio y se deja un valor
  por nombre, también al leer sesiones viejas.
- **Ventana de login:** arranca en blanco, borra el almacén del WebView (si no,
  puede responder «ok» con una sesión vieja), se presenta como Safari en macOS,
  espera la sesión completa y solo la acepta en `music.youtube.com`; al cerrar
  borra el almacén otra vez.
- **Audio:** el demuxer de MP4 salta fragmento a fragmento al abrir; el
  `HttpSource` descartaba y volvía a pedir el rango en cada salto. Ahora un salto
  dentro del rango ya pedido espera los bytes. La primera canción pasó de
  3–4 s a ~0,4–1,5 s (0,77 s la peor medida; el motor resuelve la URL en ~80 ms).
- **Letras:** se conservan las estrofas, la línea activa crece y se resalta, la
  primera línea es el ancla antes de empezar, y hay crédito de LRCLIB. Hook para
  revisarlas: `ATIC_PLAY_OPEN=lyrics ATIC_PLAY_SEED="coldplay yellow"
  ATIC_PLAY_PLAY=1 cargo run -p atic-play`.
- **Pendiente en Mac:** poner el panel de medios (`MPNowPlayingInfoCenter` /
  `MPRemoteCommandCenter`) para las teclas multimedia y «Ahora suena»; empaquetar
  en `.app`; las carátulas que fallan se quedan con el recuadro de color; clippy
  arrastra avisos de estilo anteriores a esta rama.

## Mac · 2026-11-20 · segunda pasada

Sobre la base de arriba, la app quedó más cerca de «pulida»:

- **Panel de medios de macOS** de verdad: `MPNowPlayingInfoCenter`/`MPRemoteCommandCenter` en
  `media_controls.rs` (título, artista, álbum, duración, posición, rate, tipo audio, carátula y
  estado), comandos de play/pausa/toggle/siguiente/anterior/stop/seek, carátula servida desde
  `~/Library/Caches/atic-play/artwork/` y *App Nap* desactivado mientras suena. Verificado con
  MediaRemote (metadatos, carátula y comandos responden).
- **Menú de macOS** (`menus.rs`, solo macOS): Acerca de Atic Play, Preferencias… (⌘,), Atajos,
  Edición, Reproducción y Ventana; ⌘Q/⌘W/⌘M/⌘H y ⌘, con sus acciones. Cerrar la última ventana
  ahora cierra la app (antes quedaba un proceso zombi).
- **Preferencias**: tema Sistema/Claro/Oscuro (volver a «Sistema» ya no se rompe: seguir al
  sistema dejó de guardar la preferencia en cada cambio), «Reducir movimiento» persistente (y se
  lee `NSWorkspace.accessibilityDisplayShouldReduceMotion`), y botón para abrir los registros.
- **Acerca de**: versión, licencia, stack y letras.
- **Atajos**: se muestran con ⌘ en Mac y se añadió ⌘[ para volver; el diálogo sigue generándose de
  `BINDINGS`.
- **Bundle**: `scripts/bundle-macos.sh` crea «Atic Play.app» con icns, Info.plist (identidad
  `com.chrx3.aticplay`), firma ad-hoc de los dos binarios + bundle y verificación (`codesign
  --verify --strict`, `plutil -lint`); `README.md` documenta build, bundle, atajos y datos.
- **Audio** (auditoría aplicada): el reloj solo cuenta frames con audio (antes se adelantaba
  durante la carga y los saltos), `started_audio` no despausa si el usuario pausó mientras cargaba,
  `stop()` cancela también la descarga HTTP del decoder (adios hilos vivos 15 s), buffer acotado
  (compacta lo leído), seek al final = EOF, 408/425/429/5xx reintentan, `ureq::Agent` compartido
  entre pistas, error limpia cola y reloj, y el dispositivo debe ofrecer salida f32 con un mensaje
  claro. Tests nuevos: reloj en silencio, cola limpia en error, pausa durante carga, los tres de
  red (seek al final, buffer acotado, seek en rango que llega).
- **Cuenta/sesión** (auditoría aplicada): `logout` borra primero el secreto y avisa si algo falló
  (la UI ya no miente), `Session`/`FileSession` redactan cookies en `Debug`, la ventana de login
  corre **incógnito** y borra los restos que dejaba en `~/Library/HTTPStorages`,
  `~/Library/WebKit` y `~/Library/Caches`; valida la sesión ya filtrada, mensajes en español, se
  muestra cuando carga la primera página (sin parpadeo), no aparece en el Dock y borra `.part`.
  La sesión vencida se detecta desde cualquier llamada (`AtomicBool`) y no solo en inicio/buscar.
- **UI**: fila actual marcada también en pausa, botón ⋮ en las filas de canciones (Me gusta /
  agregar a lista), corazón deshabilitado sin canción, errores humanos en letras y «agregar a
  lista», copy «Sin canción» / «Elige una canción…», maximizado se guarda, y el tinte de la
  portada se suavizó para que no pinte toda la app con colores muy saturados.
- **Caché de carátulas**: los covers grandes se escriben como archivo para el panel (se limpian
  solos a partir de 300 archivos).

Pendiente cómodo para otra pasada: teclado en tarjetas y sugerencias de búsqueda, Dock menu con
transporte, verificar el panel de medios de Windows, quitar el `[patch]` de gpui-m3 antes de
publicar y notarizar el bundle para repartirlo. El login completo con credenciales sigue sin
probarse de punta a punta (el flujo sí llega a la página de Google).

- Extra de esta pasada: Dock menu con Reproducir/Pausar, Siguiente y Anterior; menú **Ver** con
  pantalla completa (⌃⌘F); README con capturas en `docs/screenshots/`; los *.app del bundle
  quedan ignorados por git.

## Mac · 2026-11-20 · tercera pasada (teclado, reintentos, detalles)

- **Teclado en toda la app**: las sugerencias de búsqueda se navegan con ↑ ↓ y se eligen con
  Enter (resaltado con `secondary_container`, y el giro de carga ya no asoma por debajo del
  panel); las tarjetas de las grillas y las filas de canciones reciben foco con Tab y se abren
  con Enter/Espacio, con anillo de foco; Escape cierra diálogos y hojas; el campo de «nueva
  lista» toma el foco al abrirse y Enter crea la lista. `song_menu_button` pasa a 40 px de área.
- **Carátulas**: las que fallan se reintentan con espera (3 s, 10 s, 30 s) en vez de quedarse en
  el degradado para siempre; test del backoff. Los covers grandes se guardan para el panel y se
  podan a 300 archivos.
- **Detalles**: fila actual marcada también en pausa, copys «Sin canción» / «Elige una canción…»,
  errores humanos en letras y listas, tema suavizado, maximizado guardado.
- La app ya está completa para usar: login, biblioteca, búsqueda, letras, cola, panel del
  sistema, menús, preferencias, teclado y bundle firmado ad-hoc.

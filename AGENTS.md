# Trabajo con agentes en Atic Play

Atic Play es un reproductor de música de escritorio en Rust puro, con
[GPUI](https://crates.io/crates/gpui) y [gpui-m3](https://github.com/chrx3/gpui-m3)
(Material 3 Expressive). Objetivo: rápido, cómodo y fácil.

## Mapa

| Crate | Qué hace |
| --- | --- |
| `crates/ytmusic` (`play-ytmusic`) | Cliente propio de YouTube Music: búsqueda, inicio, álbum, artista, playlist, cola, URL de audio |
| `crates/audio` (`play-audio`) | Motor de audio: descarga por rangos HTTP, decodifica (symphonia) y suena (cpal) |
| `crates/lyrics` (`play-lyrics`) | Letras sincronizadas desde LRCLIB y parser LRC |
| `crates/account` (`play-account`) | Sesión de Google (llavero o archivo privado) y la ventana de login `atic-play-login` |
| `crates/provider` (`play-provider`) | El contrato de proveedor de música (`Provider`), el `Hub` con ids compuestos `proveedor:id`, la resolución diferida de audio (`resolve`), emparejamiento entre proveedores, calidad y preferencias |
| `crates/subsonic` (`play-subsonic`) | Proveedor Subsonic / OpenSubsonic (Navidrome, Airsonic) |
| `crates/jellyfin` (`play-jellyfin`) | Proveedor Jellyfin: tu música del servidor, con portadas y letras |
| `crates/external` (`play-external`) | Adaptadores externos: programas de terceros que traen música de otros servicios (ver `docs/EXTERNAL_PROVIDERS.md`) |
| `crates/local` (`play-local`) | Proveedor de la biblioteca local: escanea carpetas y suena desde el disco |
| `crates/import` (`play-import`) | Importación de tu propia biblioteca de Spotify (API con tu client ID o carpeta de «Download your data»), completado de ISRC con MusicBrainz y proveedor de solo lectura `ImportedProvider` («Importadas») |
| `crates/scrobble` (`play-scrobble`) | Scrobbling a ListenBrainz y Last.fm (cola persistente, reintentos), e importación de queridas |
| `crates/app` (`atic-play`) | La app GPUI. Habla con un `Hub` de proveedores (`src/providers/`: YouTube Music `ytm`, el catálogo de prueba `fake` y las fuentes del usuario, que arma `providers::build_source`). Las fuentes (servidores Subsonic y Jellyfin, adaptadores externos, carpetas) se administran en `src/sources_ui.rs` y su lógica pura está en `src/sources.rs` |

La API pública de cada `lib.rs` es el contrato entre crates: no cambies nombres
ni campos sin avisar en tu informe final.

## Código limpio y propio (obligatorio)

- Licencia **MIT OR Apache-2.0**. Todo el código se escribe desde cero.
- **No leas, copies ni traduzcas** código de otros reproductores o clientes de
  YouTube / YouTube Music (Echo-Music, Metrolist, InnerTune, ViMusic, NewPipe,
  rustypipe, yt-dlp, ytmusicapi, YouTube.js, Piped, etc.), ni de la carpeta
  `C:\dev\ytm-player` ni de `C:\dev\research`. No los agregues como dependencia.
- Sí puedes: hacer peticiones reales a los endpoints para ver qué responden,
  leer la documentación de las librerías que usas (ureq, symphonia, cpal,
  gpui, gpui-m3) y el código de gpui-m3, que es nuestro.

## Compilar sin tumbar el PC

- Target compartido: `C:\dev\atic-play\target` (el normal). Cargo bloquea el
  directorio: si otro agente compila, espera; no uses otro target dir.
- Usa `-j 4`. Nunca lances dos compilaciones a la vez.
- Solo el agente de la app compila `atic-play` (GPUI tarda minutos y usa mucha
  memoria). Los demás: `cargo test -j 4 -p <su-crate>`.
- No corras `cargo update` a ciegas ni `cargo clean`.

## Estilo

- Comentarios y mensajes en inglés en el código; textos de la UI en español
  de Chile (tuteo).
- Archivos en UTF-8.
- Pruebas: unitarias con JSON/LRC de ejemplo guardados en `tests/fixtures`;
  las que tocan la red van con `#[ignore]` y se corren a mano.
- No hagas commits ni push: el orquestador los hace.

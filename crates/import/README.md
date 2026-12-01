# play-import

Trae tus playlists y tu biblioteca de Spotify a Atic Play para emparejarlas con tus
otras fuentes. Solo lectura: nada se escribe de vuelta a Spotify.

## Postura sobre la política de Spotify

Esto es una **transferencia iniciada por ti de tus propios datos** hacia tu biblioteca
local, no una integración viva ni un reproductor de Spotify:

- Registra **tu propio client ID** en el [dashboard de Spotify](https://developer.spotify.com/dashboard)
  (app en modo desarrollo: cuenta Premium del dueño, máx. 5 usuarios). Atic Play no distribuye
  ningún client ID.
- Solo se piden scopes de lectura (`playlist-read-private`, `playlist-read-collaborative`,
  `user-library-read`, `user-follow-read`).
- Se guarda lo mínimo para emparejar (título, artistas, álbum, duración, ISRC, URI de origen);
  sin analíticas ni perfiles. El botón «Desconectar y borrar» (`forget_all` + `ImportedProvider::forget`
  + borrar los tokens del llavero) lo elimina todo.
- El contenido mantiene su atribución (la URI de origen) y nunca se descarga, se re-sirve ni se
  usa para aprendizaje automático (Developer Policy III.5 / III.9 / II.5).

## Formas de importar

1. **API web** (`SpotifyClient`): tus me gusta, playlists (con `snapshot_id` para importar solo lo
   que cambió con `import_since`), álbumes guardados y artistas seguidos. Una 403 en una playlist
   ajena la deja como «solo metadatos» sin abortar la importación.
2. **Carpeta de «Download your data»** (`takeout::import_dir`): apunta a la carpeta YA DESCOMPRIMIDA
   (los nombres y formas del ZIP no están documentados: se buscan `Playlist*.json` y
   `YourLibrary.json` por patrón y se parsean con tolerancia). Ese formato no trae ISRCs.
   El crate `zip` no está en el `Cargo.lock` del workspace y este crate no agrega dependencias
   nuevas, así que no se lee el `.zip` directamente: descomprímelo con cualquier herramienta.

## Completar ISRCs

`MusicBrainzClient` rellena ISRC/MBID de las pistas que no los traen (`lookup_isrc` por código,
`search_recording` por título/artista/duración), con límite de 1 petición por segundo y caché
en memoria. Necesita un `User-Agent` descriptivo.

## Guardado y proveedor

`model::save`/`load` guardan la biblioteca en un JSON versionado con escritura atómica en el
directorio que le pases (tolerante a corrupción: un archivo dañado es un error, nunca media
biblioteca). `ImportedProvider` la sirve como fuente de solo lectura (`imported`) para que el
`resolve` de `play-provider` empareje cada pista por ISRC o metadatos con tus demás fuentes.

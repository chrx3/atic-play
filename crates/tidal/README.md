# play-tidal

Trae tus playlists y tu biblioteca de Tidal a Atic Play para emparejarlas con tus
otras fuentes. Solo lectura: nada se escribe de vuelta a Tidal y nada suena desde Tidal.

## Postura

Esto es una **transferencia iniciada por ti de tus propios datos** hacia tu biblioteca
local, no una integración viva ni un reproductor de Tidal:

- Registra **tu propio client ID** en el [portal de desarrolladores de Tidal](https://developer.tidal.com)
  (una app en modo desarrollo). Atic Play no distribuye ningún client ID.
- Solo se piden scopes de lectura (`collection.read`, `playlists.read`, `user.read`):
  ni escritura, ni reproducción, ni scopes de audio.
- Se guarda lo mínimo para emparejar (título, artistas, álbum, duración, ISRC, URI de origen);
  sin analíticas ni perfiles. El botón «Desconectar y borrar» (`play_import::forget_all` +
  `ImportedProvider::forget` + borrar los tokens del llavero) lo elimina todo.
- El contenido mantiene su atribución (la URI de origen `tidal:track:{id}`) y nunca se descarga,
  se re-sirve ni se usa para aprendizaje automático.
- Los [términos de desarrollador de Tidal](https://developer.tidal.com/documentation/guidelines/guidelines-developer-terms-3_0)
  (v3.0) son de **uso no comercial** y exigen aprobación para ciertos usos: Atic Play no
  reproduce ni almacena audio de Tidal. **Tú eres responsable de cumplir esos términos.**
  [no verificado]: el portal es una SPA que no carga sin JavaScript, así que el texto
  exacto de los términos no se pudo leer en esta revisión; solo su título y su URL.

## Qué hace

`TidalClient` (autorización OAuth2 con PKCE reutilizando `play-import::pkce`, cliente
paginado con reintentos y `Retry-After`) lee, con tu login:

- tus me gusta (`liked_tracks`), tus álbumes guardados (`saved_albums`) y tus artistas
  seguidos (`followed_artists`);
- tus playlists (`playlists`) y sus canciones (`playlist_items`): una lista ajena o
  colaborativa que el servicio no deja ver queda como «solo metadatos» (nombre sin
  canciones) en vez de abortar la importación.

`import_library` lo junta todo en un `ImportedLibrary` con `source = "tidal"` (variante
`ImportSource::TidalApi` de `play-import`), que `ImportedProvider` sirve como fuente de
solo lectura («Importadas») para que el `resolve` de `play-provider` empareje cada canción
por ISRC o metadatos con tus demás fuentes. `lookup_isrc` completa metadatos de pistas de
otras fuentes con el filtro oficial por ISRC (solo lectura; sin audio).

## Qué NO hace

Reproducción, manifiestos de audio (`trackManifests`), archivos (`trackFiles`, descargas),
previews ni nada que suene: la API oficial los reserva a tiers de acceso superiores y esta
importación jamás los pide.

## La API oficial (resumen verificado)

Fuente: la especificación OpenAPI oficial
[`tidal-api-oas.json`](https://tidal-music.github.io/tidal-api-reference/tidal-api-oas.json)
(versión `2026.12.01.2`), servidor `https://openapi.tidal.com/v2`. Todo se intercambia como
documentos `application/vnd.api+json` (JSON:API): `data`, `included`, `links.next` con
`page[cursor]` opaco, tamaños en `meta.total`, duraciones en ISO-8601 (`PT3M5S`), códigos
de país ISO 3166-1 alfa-2 (`countryCode`) y locales BCP 47. Lo que no se pudo confirmar
contra un servicio real o contra el portal (que no carga) se marca `[no verificado]`.

| Afirmación | URL |
|---|---|
| Autorización OAuth2 + PKCE: `https://login.tidal.com/authorize`, tokens en `https://auth.tidal.com/v1/oauth2/token` | `tidal-api-oas.json` → `components.securitySchemes.Authorization_Code_PKCE` |
| Guía de autorización (portal, SPA) | https://developer.tidal.com/documentation/api-sdk/api-sdk-authorization |
| Scopes `collection.read`, `playlists.read`, `user.read` (tier `THIRD_PARTY`); `r_usr`/`w_usr` son `INTERNAL` y no se piden | `tidal-api-oas.json` → `securitySchemes…x-scopes-required-access-tier` |
| Colección: `GET /userCollectionTracks/me/relationships/items` (scope `collection.read`) | `tidal-api-oas.json` → `paths./userCollectionTracks/{id}/relationships/items.get` |
| Álbumes, artistas y playlists guardadas: mismos patrones en `userCollectionAlbums`, `userCollectionArtists`, `userCollectionPlaylists` | `tidal-api-oas.json` → `paths./userCollectionAlbums…`, `./userCollectionArtists…`, `./userCollectionPlaylists…` |
| Playlists propias: `GET /playlists?filter[owners.id]=me` (scope `playlists.read`) | `tidal-api-oas.json` → `paths./playlists.get` |
| Ítems de una lista: `GET /playlists/{id}/relationships/items` (mezcla `tracks` y `videos`) | `tidal-api-oas.json` → `paths./playlists/{id}/relationships/items.get` |
| Filtro por ISRC: `GET /tracks?filter[isrc]=…` (uno: con paginación; varios: uno por código, sin paginación) + `countryCode` | `tidal-api-oas.json` → `paths./tracks.get`, parámetro `filter[isrc]` |
| Pistas: `title`, `version`, `duration` (ISO-8601), `isrc` (nullable); relaciones `artists`, `albums` | `tidal-api-oas.json` → `components.schemas.Tracks_Attributes` |
| Lo inaccesible se comporta como si no existiera (de ahí el 404 como «solo metadatos») | `tidal-api-oas.json` → `info.description` (scopes) |
| Respuestas de error estándar `400/403/404/429/500/503` como objetos de error JSON:API | `tidal-api-oas.json` → cualquier `paths.*.get.responses` |
| Términos de desarrollador v3.0 (uso no comercial) | https://developer.tidal.com/documentation/guidelines/guidelines-developer-terms-3_0 |

`[no verificado]`: si Tidal acepta URIs de redirección loopback
(`http://127.0.0.1:<puerto>/callback`) o solo URIs exactas registradas (el portal no
carga); los campos exactos del endpoint de tokens (se asume el formulario estándar de
OAuth2 + PKCE); las rutas `include` exactas que acepta cada endpoint de relación (el
lector tolera lo que llegue); la vida útil del access token (se asume una hora); los
límites de tasa numéricos; y todo comportamiento contra Tidal real.

## Alternativa manual

Si el portal no acepta el loopback, registra cualquier URI que acepte, autoriza con
`authorize_url` y pega la dirección a la que aterrizó el navegador en
`parse_callback_url` (verifica el `state` igual que el listener).

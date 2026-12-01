# Fixtures de `play-jellyfin`

Respuestas recortadas de la demo pública https://demo.jellyfin.org/stable
(Jellyfin Server 12.4.0, usuario `demo`), tomadas el 2026-12-01 solo con
llamadas de lectura. Lo volátil (`PlayCount`, `LastPlayedDate`) cambia con el
uso compartido de la demo: los tests solo afirman campos estables.

- Reales, recortadas (sin `ImageBlurHashes`, `BackdropImageTags`, `Chapters`;
  `MediaSources` reducido a contenedor, tamaño, bitrate y el stream de audio;
  `playlist_items` y `lyrics` limitadas a las primeras filas):
  `public_info`, `audio`, `albums`, `artists`, `playlists`, `album`,
  `album_tracks`, `artist`, `similar`, `lyrics`, `playlist_items`, `search`,
  `user_me`.
- Escritas a mano (llamadas de escritura o con secretos, nunca pedidas a la demo):
  `auth` (forma de `AuthenticateByName` con un token falso) y
  `playlist_created` (forma de `POST /Playlists`).

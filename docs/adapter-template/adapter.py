#!/usr/bin/env python3
"""Adaptador de ejemplo para Atic Play: un programa que habla JSON-RPC 2.0 por stdio.

Solo usa la biblioteca estándar de Python 3. Responde `initialize`, una búsqueda con
dos pistas de prueba y `audio.resolve` con una grabación de dominio público.
Úsalo como punto de partida para tu propio adaptador y verifícalo con
`play-adapter-check`.
"""

import json
import sys

# Dos pistas de prueba: existen para que `play-adapter-check` tenga ids reales.
TRACKS = [
    {
        "id": "prueba-1",
        "title": "Canción de prueba uno",
        "artist": "Artista de prueba",
        "durationMs": 187_000,
    },
    {
        "id": "prueba-2",
        "title": "Canción de prueba dos",
        "artist": "Artista de prueba",
        "durationMs": 203_000,
    },
]

# «The Army Song», interpretada por la United States Army Band: una grabación de
# dominio público (obra del gobierno federal de EE. UU.) alojada en Wikimedia Commons.
# Verificado: responde `206` con `Accept-Ranges: bytes` (necesario para saltar).
SAMPLE_URL = "https://upload.wikimedia.org/wikipedia/commons/c/cd/The_Army_Song_-_Band_and_Chorus_-_United_States_Army_Band.mp3"


def track(track_id):
    for track in TRACKS:
        if track["id"] == track_id:
            return track
    return None


def not_found(what):
    return {"code": 1002, "message": "not found: " + what}


def handle(method, params):
    if method == "initialize":
        return {
            "providerId": "plantilla",
            "name": "Adaptador plantilla",
            "apiVersion": "1.0",
            "capabilities": ["catalog", "stream"],
            "permissionsInUse": {},
        }
    if method == "catalog.search":
        return {"songs": TRACKS, "albums": [], "artists": [], "playlists": []}
    if method == "catalog.suggestions":
        query = (params.get("query") or "").strip()
        return {"suggestions": [query + " de prueba"] if query else []}
    if method == "catalog.home":
        return {
            "shelves": [
                {
                    "title": "Prueba",
                    "cards": [
                        {"kind": "song", "id": t["id"], "title": t["title"], "artist": t["artist"]}
                        for t in TRACKS
                    ],
                }
            ]
        }
    if method == "catalog.album":
        raise _error(not_found("album"))
    if method == "catalog.artist":
        raise _error(not_found("artist"))
    if method == "catalog.playlist":
        raise _error(not_found("playlist"))
    if method == "catalog.upNext":
        # Devuelve la cola empezando por la pista pedida (o la primera si no la hay).
        wanted = params.get("trackId")
        ordered = [t for t in TRACKS if t["id"] == wanted] + [t for t in TRACKS if t["id"] != wanted]
        return {"tracks": ordered}
    if method == "catalog.lookupIsrc":
        return {"track": None}
    if method == "audio.resolve":
        if track(params.get("trackId")) is None:
            raise _error(not_found("track"))
        return {"kind": "http", "url": SAMPLE_URL, "mime": "audio/mpeg", "codec": "mp3"}
    if method == "account":
        return {"name": "Cuenta de prueba"}
    if method == "auth.status":
        return {"signedIn": False}
    raise _error({"code": -32601, "message": "unknown method: " + method})


class _error(Exception):
    pass


def main():
    out = sys.stdout
    for line in sys.stdin:
        if not line.strip():
            continue
        try:
            incoming = json.loads(line)
        except json.JSONDecodeError:
            continue  # Sin id no hay a quién responder.
        method = incoming.get("method", "")
        request_id = incoming.get("id")
        if request_id is None:
            continue  # Notificaciones (`initialized`, `$/cancelRequest`): nada que responder.
        params = incoming.get("params") or {}
        try:
            answer = {"jsonrpc": "2.0", "id": request_id, "result": handle(method, params)}
        except _error as error:
            answer = {"jsonrpc": "2.0", "id": request_id, "error": error.args[0]}
        out.write(json.dumps(answer) + "\n")
        out.flush()


if __name__ == "__main__":
    main()

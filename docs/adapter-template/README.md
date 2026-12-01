# Plantilla de adaptador para Atic Play

Un adaptador mínimo y funcional en Python 3 (solo biblioteca estándar) para usar
como punto de partida. Responde `initialize`, `catalog.search` con dos pistas de
prueba y `audio.resolve` con una grabación de dominio público
(«The Army Song» por la United States Army Band, vía Wikimedia Commons).

## Probarla

```bash
chmod +x adapter.py
# El sha256 de provider.json debe coincidir con adapter.py; si lo editas,
# recalcúlalo:
shasum -a 256 adapter.py
```

Luego verifícala como haría Atic Play (sin pedir consentimiento: es una
herramienta para autores, úsala con una cuenta de prueba):

```bash
cargo run -j 4 -p play-external --bin play-adapter-check -- /ruta/a/adapter-template
```

## Convertirla en tu adaptador

1. Copia esta carpeta con tu `providerId` (minúsculas, números y guiones, 2–32
   caracteres) y renombra lo necesario.
2. Cambia `providerId`, `name` y `SAMPLE_URL` en `adapter.py`.
3. Implementa los métodos de las capacidades que declares (ver
   `docs/EXTERNAL_PROVIDERS.md`): cada respuesta nueva debe mantener la forma
   camelCase y los límites (10×100 estantes/tarjetas, 500 pistas, URL ≤ 2048).
4. Recalcula el `sha256` de `provider.json` con el ejecutable final.
5. Corre `play-adapter-check` hasta que pase limpio y lee
   `docs/COMMUNITY_ADAPTERS.md` antes de publicar.

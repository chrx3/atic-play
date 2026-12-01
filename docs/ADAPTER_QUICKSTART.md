# Inicio rápido: tu primer adaptador en 10 minutos

Un adaptador es un programa aparte —en cualquier lenguaje— que Atic Play lanza como
subproceso y con el que habla **JSON-RPC 2.0 por stdio** (un mensaje por línea).
Atic Play nunca ejecuta nada al descubrir tu carpeta: solo lee tu `provider.json`.
Ejecutarlo exige la aprobación explícita de quien lo instala.

## 1. Copia la plantilla (2 min)

```bash
cp -r docs/adapter-template /tmp/mi-servicio
cd /tmp/mi-servicio
chmod +x adapter.py
```

La plantilla (`adapter.py`, `provider.json`, `README.md`) solo usa la biblioteca
estándar de Python 3. Responde `initialize`, una búsqueda con dos pistas de prueba
y `audio.resolve` con una grabación de dominio público.

Abre `provider.json` y cambia `providerId` (minúsculas, números y guiones, 2–32
caracteres: tiene que coincidir con el nombre de tu carpeta), `name` y `version`.
La carpeta debe llamarse igual que tu `providerId`: renómbrala si hace falta.

## 2. Entiende el ciclo de vida (2 min)

1. **Descubrir**: Atic Play lee tu `provider.json`. Estado: inactivo, sin verificar.
2. **Consentir**: la app muestra tu nombre, versión, hash y permisos. Sin
   aprobación no se ejecuta nada.
3. **Activar**: Atic Play lanza tu programa con un entorno **limpio** (sin las
   variables del usuario, sin secretos de otros proveedores) y `ATIC_DATA_DIR`
   apuntando a tu carpeta privada de datos. Guarda ahí tus tokens (con permisos
   `0600`): el host jamás los ve.
4. **Saludar**: el host envía `initialize` (5 s de plazo); respondes quién eres y
   tus capacidades, y luego llega la notificación `initialized`.
5. **Usar**: llamadas por `id` (`catalog.search`, `audio.resolve`…). Responde por
   stdout, una línea JSON por mensaje; a stderr solo van registros humanos.
6. **Apagar**: el host cierra tu stdin. **Sal al cerrarse tu stdin en menos de 2 s**
   (un `for linea in sys.stdin` termina solo): si no sales, te matan.

## 3. Responde lo mínimo (3 min)

Cada pedido es `{"jsonrpc": "2.0", "id": 1, "method": "catalog.search",
"params": {...}}`. Respondes `{"jsonrpc": "2.0", "id": 1, "result": {...}}` o, si
algo falla, `{"jsonrpc": "2.0", "id": 1, "error": {"code": 1002, "message": "…"}}`
con los códigos 1001–1008 del protocolo. Sin `id` son notificaciones: no se
responden (`initialized`, `$/cancelRequest`).

Lo mínimo para sonar:

- `initialize` → `{providerId, name, apiVersion: "1.0", capabilities}`.
- `catalog.search{query}` → `{songs: [{id, title, artist, …}], albums: [],
  artists: [], playlists: []}`. Los ids son **nativos**: sin `:` ni saltos de línea.
- `audio.resolve{trackId}` → `{kind: "http", url}` con `http(s)` y URL de ≤ 2048
  bytes. La URL **debe aceptar `Range: bytes=0-0`** (responder `206`): sin rangos,
  el reproductor la rechaza porque no puede saltar.

Mira `adapter.py`: son 150 líneas comentadas que ya hacen esto.

## 4. Verifica con `play-adapter-check` (2 min)

```bash
cargo run -j 4 -p play-external --bin play-adapter-check -- /tmp/mi-servicio
```

La herramienta **ejecuta tu adaptador** como lo haría Atic Play (mismo entorno
limpio, mismos límites y tiempos), sin pedir consentimiento porque es para su
autor. Revisa el manifiesto, el saludo, cada capacidad declarada, los límites
(8 MiB, 10×100 estantes/tarjetas, 500 pistas, URL ≤ 2048), ids nativos, errores
tipados, cancelación y apagado limpio. Sale con código distinto de cero si hay
FALLOS; `--json` da el informe para CI y `--quick` omite los sondeos lentos.

Si editaste `adapter.py`, recalcula su hash antes (`shasum -a 256 adapter.py` y
pégalo en `provider.json`): el verificador —igual que el host— exige que el
`sha256` declarado coincida con el ejecutable real.

## 5. Instálalo y publica (1 min)

Copia tu carpeta a la carpeta de adaptadores y apruébala en Atic Play (Fuentes de
música). El consentimiento caduca si tu ejecutable cambia: cada cambio exige una
aprobación nueva.

Antes de publicar, lee `docs/COMMUNITY_ADAPTERS.md`: repositorio propio con
licencia propia, releases con checksum SHA-256, lista de seguridad para autores y
qué debe revisar quien instala. Y respeta los términos del servicio al que te
conectes: un adaptador que acceda a un servicio comercial por vías no autorizadas
por ese servicio puede violar sus términos y poner en riesgo la cuenta del usuario.

El protocolo completo —métodos, formas, errores, tiempos y amenazas— está en
`docs/EXTERNAL_PROVIDERS.md`.

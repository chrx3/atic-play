# Adaptadores de la comunidad: publicar e instalar

Atic Play no aloja, recomienda ni respalda adaptadores de terceros. Cada adaptador
es código de un tercero con su propia licencia: vive en su propio repositorio,
corre en tu equipo con tus permisos y solo funciona si lo apruebas explícitamente.

## Responsabilidad

**Autores**: cada autor debe respetar los términos del servicio al que se conecta.
Un adaptador que acceda a un servicio comercial por vías no autorizadas por ese
servicio puede violar sus términos y poner en riesgo la cuenta del usuario.
Publica solo adaptadores que usen vías autorizadas (API pública, tu propia
biblioteca, archivos locales) o con autorización del servicio.

**Usuarios**: instalar un adaptador es ejecutar código de un tercero en tu equipo.
Revisa su origen antes de aprobarlo.

## Publicar tu adaptador (autores)

1. **Repositorio propio** con licencia propia (compatible con que otros lo lean y
   lo auditen). Nombra el proyecto `atic-adapter-<servicio>` para que se encuentre
   fácil.
2. **La carpeta del adaptador** (`<provider-id>/`) con tu ejecutable y
   `provider.json`. El `providerId` (minúsculas, números y guiones, 2–32
   caracteres) debe coincidir con el nombre de la carpeta.
3. **Releases con checksum SHA-256**: publica el archivo y su hash (el mismo que
   va en el `sha256` del manifiesto). Quien instala debe poder comprobar que lo
   descargado coincide con lo declarado. Cómo calcularlo:
   `shasum -a 256 <tu-ejecutable>`.
4. **Pasa el verificador**: `play-adapter-check <tu-carpeta>` limpio (cero
   FALLOS) antes de cada release. Si cambias el ejecutable, el consentimiento de
   tus usuarios caduca y deben aprobar de nuevo: avísalo en tus notas.
5. **Declara solo lo que necesitas**: capacidades (`capabilities`) y permisos
   (`networkHosts` exactos, `allowLocalFileAudio`, `allowBrowserOpen`) mínimos.
   Todo lo que declares aparece en el diálogo de consentimiento.

### Lista de seguridad para autores

- Sin telemetría ni rastreadores: si tu adaptador habla a la red, que sea solo
  con los hosts declarados y solo para su función.
- Sin ejecutar código descargado: no descargues ni lances binarios o scripts en
  tiempo de ejecución.
- Secretos (tokens, cookies, claves) solo en tu propio `ATIC_DATA_DIR`, con
  permisos `0600`. Nunca los imprimas en stderr ni los devuelvas en respuestas:
  el host nunca los ve y jamás debe verlos.
- Dependencias fijadas (versiones exactas) y licencia compatible en todo lo que
  empaquetes.
- Sin pedir permisos de más: si no lees archivos locales, no pidas
  `allowLocalFileAudio`; si no abres el navegador, no pidas `allowBrowserOpen`.
- Maneja `$/cancelRequest` (responde `REQUEST_CANCELLED`) y sal al cerrarse
  stdin en menos de 2 s, sin dejar procesos huérfanos.

## Instalar un adaptador (usuarios)

1. **Lee el manifiesto** (`provider.json`): quién lo firma, qué capacidades y
   permisos declara, qué hosts de red usará.
2. **Revisa el código** (o instala solo de autores en quienes confíes) y
   **comprueba el hash** SHA-256 del ejecutable contra el declarado.
3. **El consentimiento**: Atic Play te muestra nombre, versión, ruta, hash y
   permisos antes de ejecutar nada, y te advierte que es código de un tercero.
   Sin tu aprobación no se ejecuta. Si el programa cambia, la aprobación caduca.
4. **El sandbox (macOS)**: cuando está activo, el adaptador solo puede escribir
   en su propia carpeta de datos, no accede al llavero ni a tu `~/Library`, y sin
   hosts declarados no tiene red. No protege todo (lee la sección siguiente): la
   defensa principal sigue siendo no aprobar lo que no conozcas. En Windows y
   Linux todavía no hay sandbox: los permisos se muestran y se fijan en el
   consentimiento, pero no se imponen.
5. **Desinstalar**: borrar la carpeta del adaptador revoca su aprobación.

## Qué protege el sandbox y qué no (léeme)

En macOS, con el modo `Auto` (el predeterminado) y `sandbox-exec` disponible, el
adaptador corre con un perfil de Seatbelt generado desde tu manifiesto:

- ✅ Escritura confinada a su `ATIC_DATA_DIR` y a su temporal propio.
- ✅ Sin acceso al llavero ni a la `~/Library` del usuario.
- ✅ Sin red cuando `networkHosts` está vacío.
- ⚠️ Con hosts declarados hay red saliente en general: Seatbelt no filtra por
  nombre de host, así que una lista declarada no restringe a esos hosts.
- ❌ No limita CPU ni memoria.
- ❌ No oculta los archivos que sí puede leer (su carpeta, el sistema): un
  adaptador malicioso con red podría exfiltrar lo que lee.

## Adaptadores conocidos de la comunidad

| Adaptador | Servicio | Repositorio | Estado del verificador |
|---|---|---|---|
| _Vacía: agrega el tuyo por pull request_ | | | |

Para agregar el tuyo abre un pull request que agregue una fila con el nombre, el
servicio, el enlace a tu repositorio y el resultado de `play-adapter-check`.
No se listan adaptadores de servicios comerciales sin vías autorizadas.

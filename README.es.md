# TuxVI — Puerto nativo de VIctory para Linux (en desarrollo)

TuxVI es un fork de
[Belobug/VIctory-Belobug-AMD](https://github.com/Belobug/VIctory-Belobug-AMD),
basado en el proyecto original [VIctory](https://github.com/Marvisak/VIctory)
de Marvisak y sus colaboradores. Es un puerto nativo para Linux y una capa de
compatibilidad para ejecutar el binario del juego de Xbox Series X.

**Este repositorio no contiene archivos, código ni recursos del juego.**
Necesitas tu propia copia del juego. No está afiliado ni cuenta con el aval
del desarrollador o editor del juego.

## Estado de este fork

El puerto para Linux sigue en desarrollo activo. El cargador, la ruta de
memoria y almacenamiento, el backend gráfico, el backend de audio y la HLE de
entrada están implementados; la ejecución del juego se detiene antes del
primer fotograma renderizado. Probado en una sola máquina: Linux x86-64,
NVIDIA GeForce RTX 3070, PipeWire y Vulkan 1.3.

| Componente | Estado en la máquina Linux de prueba |
|------------|--------------------------------------|
| Arranque y carga PE/COFF (`victory-loader`) | Funciona: cargador PE nativo mediante ELF/mmap, configuración del TEB/TLS en el segmento GS y callbacks TLS |
| Almacenamiento y memoria (`victory-hle`) | Funciona: páginas físicas XMem respaldadas por `memfd`, división de placeholders de `VirtualAlloc`/`VirtualFree` y apertura de los 12 archivos `.rpf` mediante DirectStorage |
| Shaders y backend GPU (`victory-shader` + `victory-gpu`) | Pasan las suites de pruebas unitarias y de GPU: emisión de RDNA a SPIR-V con muestreo de UBO/SSBO/texturas 2D y samplers estáticos (216 pruebas aprobadas); renderizado dinámico de Vulkan 1.3, listas de comandos diferidas, conjuntos de descriptores y lectura de `PresentX` (75 pruebas aprobadas). El arranque del juego se detiene antes del primer fotograma, durante una asignación temprana del arena lineal de caché de shaders (`0x144db9277`) |
| Audio (backend WASAPI sobre `PipeWire`) | Implementado |
| Entrada (HLE de teclado y mandos de `GameInput`) | Implementada |
| Guardados / plataforma GDK (`XUser` / `XGameSave`) | Aún no implementados |

### Cambios de este fork respecto a upstream

**Plataforma y cargador PE**
- Se ejecuta como un proceso nativo de Linux: un cargador ELF mapea las
  imágenes PE/COFF del juego y configura el estado TEB/TLS en el segmento GS,
  incluidos los callbacks TLS.
- Sustituye las dependencias de Windows y GDK por HLE para Linux, con
  `futex` y variables de condición para la sincronización.

**Memoria y DirectStorage**
- Usa memoria física respaldada por `memfd` para las páginas XMem y mapeos
  de Linux para la memoria virtual del juego, incluida la división de
  placeholders mediante la HLE de `VirtualAlloc`/`VirtualFree`.
- DirectStorage abre los 12 archivos `.rpf` del juego a través de la capa de
  compatibilidad para Linux.

**Gráficos y shaders**
- Usa `ash` con Vulkan 1.3 en lugar de DXIL y D3D12; el comportamiento de
  shaders RDNA se emite como SPIR-V.
- El backend GPU usa renderizado dinámico, listas de comandos diferidas,
  conjuntos de descriptores y lectura de `PresentX`. La cobertura de shaders
  incluye UBO, SSBO, muestreo de texturas 2D y samplers estáticos.

**Audio y entrada**
- Implementa un backend WASAPI sobre PipeWire y HLE de GameInput para la
  entrada de teclado y mandos.

### Cómo se ejecuta aquí

Compila y ejecuta el puerto para Linux con:

```sh
cargo build -p victory
VICTORY_OUTPUT=1920x1080 VICTORY_RENDER_SCALE=1.0 VICTORY_UPSCALER=6 ./target/debug/victory run --execute --unimplemented zero <path/to/executable>
```

### Problemas conocidos

- El arranque del juego se detiene durante la asignación temprana del arena
  lineal de caché de shaders (`0x144db9277`), antes de renderizar fotogramas.
- Aún faltan instrucciones RDNA avanzadas, como escrituras en imágenes UAV
  e indexación dinámica, y formatos de textura comprimida `BCn`.
- Faltan los stubs GDK de `XUser` y `XGameSave`; todavía no se implementaron
  los guardados ni la funcionalidad relacionada de la plataforma.
- Actualmente, `PresentX` presenta mediante lectura de vuelta a la CPU, no
  mediante una copia directa al swapchain.

### Créditos

- **[VIctory](https://github.com/Marvisak/VIctory)**, de Marvisak y sus
  colaboradores, es el proyecto original en el que se basa este trabajo.
  Está distribuido bajo la licencia GPL-3.0-or-later.
- **[Belobug/VIctory-Belobug-AMD](https://github.com/Belobug/VIctory-Belobug-AMD)**
  es el fork del que deriva TuxVI. Las contribuciones de pull requests de
  upstream que se incorporaron están acreditadas en el historial de Git.
- El desarrollo del puerto para Linux contó con la ayuda de
  [Claude Code](https://claude.com/claude-code) y Gemini (Antigravity).

---

## Del README de upstream

Lo que sigue está tomado del README del propio VIctory de upstream: qué es el
proyecto, cómo compilarlo, sus comandos y sus opciones de depuración. También
se aplican a este fork. Se omite la sección de estado de upstream porque
describe el estado de upstream y su máquina de prueba (una RX 6700 XT), no
este fork ni la máquina descrita arriba. Puedes consultarla en
[el repositorio de upstream](https://github.com/Marvisak/VIctory#readme).

# VIctory

Ejecuta Grand Theft Auto VI (Xbox Series X|S) de forma nativa en Windows, a
partir de archivos proporcionados por el usuario.

El código x86-64 del juego se ejecuta sin modificaciones dentro de nuestro
proceso; VIctory proporciona la plataforma y convierte los datos del juego,
de antemano cuando es posible y en el primer uso cuando es necesario (como
los shaders). Consulta [docs/architecture.md](docs/architecture.md).

## Primeros pasos

Requisitos: Windows 10/11 x64, una CPU con AVX2, una GPU Direct3D 12 con
shader model 6.6 (y mesh shaders para el mundo) y Rust (fijado en
`rust-toolchain.toml`).

Al arrancar, el juego también necesita varios GiB de memoria comprometida
disponible en Windows. Revisa **Comprometida** en **Administrador de tareas →
Rendimiento → Memoria**. Si `crashes.log` informa del error 1455 de Windows,
cierra otras aplicaciones o aumenta el tamaño del archivo de paginación de
Windows y vuelve a intentarlo.

```powershell
cargo xtask install-hooks                # comprueba los recursos en cada commit
copy victory.example.toml victory.toml   # luego configura tus rutas (fuera del repositorio)
cargo test --workspace                   # no necesita datos del juego
cargo run -p victory -- config           # comprueba tus rutas
```

Ejecuta el juego:

```powershell
cargo build --release -p victory
target\release\victory.exe run <game dir>\<the title's exe> --execute
```

El título de la ventana muestra la frecuencia de fotogramas. Los guardados,
la configuración y `crashes.log` se almacenan en la carpeta de datos (de
forma predeterminada `%LOCALAPPDATA%\victory\data`); los datos derivados,
en la carpeta de caché.

Entrada: mandos XInput. Un DualSense o DualSense Edge (USB o Bluetooth)
también se lee por HID y funciona como primer mando cuando no responde ningún
mando XInput. Si no hay un mando conectado, el teclado actúa como mando
mientras la ventana del juego tiene el foco:

| Teclas | Mando |
|--------|-------|
| W A S D / I J K L | stick izquierdo / derecho |
| flechas | cruceta |
| Enter, O | A, B |
| Retroceso, X, Y | B, X, Y |
| Q / E, Z / C | botones superiores, gatillos |
| F / H | clics de los sticks |
| Esc, Tab | Menú, Vista |

## Comandos

```
victory inspect <exe|dll> [--imports] [--exports]
victory census [paths...] [--missing] [--strict]
victory lib-exports <import.lib> [--list]
victory shader-info [paths...] [--verbose] [--disasm]
victory translate [paths...] [--validate] [--pipelines] [--list] [--jobs N]
victory run <exe> [--execute] [--unimplemented trap|zero] [--strict]
            [--console series-x|series-s] [-- <title arguments>]
victory config
```

Registro: `VICTORY_LOG=victory_loader=trace,info` (una compilación release
registra el nivel info y los superiores).

## Depuración

Una compilación release no incluye herramientas de depuración. Inclúyelas con:

```powershell
cargo build --profile diag -p victory --features diagnostics   # target\diag\victory.exe
```

| Variable | Efecto |
|----------|--------|
| `VICTORY_LOG=<target>=debug,...` | salida de depuración y trazas |
| `VICTORY_STACKS=20,60` | volcado de la pila de cada hilo en esos segundos |
| `VICTORY_WATCH=<rva>,...` | registra un u32 del juego cuando cambia |
| `VICTORY_KEYS=30:Enter,35:X` | pulsa teclas en esos segundos, tenga o no el foco |
| `VICTORY_CRASH_BREAKPOINTS=1` | añade a `crashes.log` las excepciones de primera oportunidad, incluso las que un controlador pueda recuperar |
| `VICTORY_CRASH_SAVE=<rva>:<len>,...` | guarda memoria del juego en la carpeta de caché si ocurre un fallo |
| `VICTORY_CAPTURE=<dir>` | guarda los fotogramas presentados (potencias de dos o `VICTORY_CAPTURE_FRAMES=<list>`) |
| `VICTORY_DUMP_TARGETS=1` | junto con las dos variables anteriores, guarda cada objetivo de renderizado de esos fotogramas |
| `VICTORY_D3D12_DEBUG=1` | capa de depuración del host |
| `VICTORY_D3D12_GBV=1` | con la anterior, validación basada en GPU (informa del uso incorrecto de descriptores en lugar de provocar un fallo; lenta) |
| `VICTORY_D3D12_DRED=1` | ante un fallo de GPU, indica la asignación afectada y los comandos en vuelo |
| `VICTORY_SKIP_PIPELINES=<hash>,...` | omite dibujos y despachos, incluso indirectos, cuyo pipeline contiene uno de los hashes de shader de 16 dígitos |
| `VICTORY_GPU_TIMING=1` | con la capa de depuración, ejecuta y mide cada lista de una carga por separado; registra las listas lentas y sus comandos más lentos |
| `VICTORY_D3D12_WARP=1` | crea el dispositivo del host en el adaptador de software (lento; no puede reiniciar el controlador) |
| `VICTORY_SHADER_LOOP_LIMIT=<n>` | limita los bucles de shaders traducidos a `n` iteraciones por lane en lugar de 2^20 (usa sus propias entradas de caché); si un valor menor acelera mucho los fotogramas del mundo, los bucles que alcanzan el límite son la causa de la lentitud |
| `VICTORY_AUDIO_CAPTURE=<file.wav>` | graba el audio reproducido por el juego (solo nuestro proceso) |
| `VICTORY_XMA_DUMP=<dir>` | guarda el contexto y la entrada de las primeras 32 voces XMA |

Cada compilación añade las excepciones no controladas, los panics y los
fallos de la GPU del host a `crashes.log`, en la carpeta de datos del juego.

Para un breakpoint de inicio (`0x80000003`), ejecuta la compilación de
diagnóstico con `VICTORY_CRASH_BREAKPOINTS=1`. Conserva la salida de consola
junto con las nuevas entradas de `crashes.log`. Si se rechaza una DLL del
host, la salida de consola incluye la pila del llamador. El rechazo es
esperado para DLL que no están permitidas por la política del host, incluida
`rpcrt4.dll`.

En Series 1.0.2.1, la ausencia de `appdata0.rpf` reprodujo el breakpoint en
`+0x2237178` antes de la primera ventana. Restaura el archivo desde el mismo
paquete y colócalo junto al ejecutable del juego. `run --execute` comprueba
que puede leer la cabecera RPF9 antes de iniciar esta compilación.

Para comparar el renderizado por hardware y por software, repite la prueba
con `VICTORY_D3D12_WARP=1` y comprueba en la consola que aparezca
`host device on the software adapter (WARP)` para confirmar que se creó el
dispositivo WARP. Compara el módulo y el desplazamiento de la excepción, los
marcos de la pila y los mensajes anteriores en ambas ejecuciones.

## Licencia

GPL-3.0-or-later. Consulta [LICENSE](LICENSE).

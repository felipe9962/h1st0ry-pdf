<img src="assets/icon.svg" width="64" height="64" alt="">

# H1st0ry PDF

Un lector de PDF escrito desde cero en Rust: analizador, intérprete, fuentes, imágenes, color,
transparencia y rasterizador propios, **sin ninguna dependencia** (solo la biblioteca estándar) y sin
MuPDF, PDFium ni Poppler por debajo. Un único binario estático que funciona igual en x86-64 y en ARM64
(Linux y macOS).

Hace dos cosas con el mismo motor:

- **Leer PDFs**: un visor en el navegador (`h1st0ry ver`), extracción de texto, datos del documento y
  exportación de páginas a PNG.
- **Competir en [pdf-arena](https://pdf-arena.com/)**: el binario es también el adaptador de la arena.

## Usarlo

```sh
h1st0ry ver documento.pdf                  # abre el visor en el navegador
h1st0ry info documento.pdf                 # páginas, tamaño, versión, cifrado, metadatos
h1st0ry texto documento.pdf -p 1-3,7       # el texto de esas páginas
h1st0ry dibujar documento.pdf -o p.png -p 2 --ppp 200
```

Todas aceptan `--clave CONTRASEÑA` para los documentos cifrados (RC4 y AES, revisiones 2 a 6).

El visor (`ver`) levanta un servidor que solo escucha en `127.0.0.1`, con una dirección secreta por
sesión, y abre la pestaña. Tiene desplazamiento continuo, zoom hasta donde haga falta (las páginas
grandes se dibujan por losas), miniaturas, índice del documento, búsqueda con resaltado, selección y
copia de texto, giro de la vista, tema claro y oscuro y atajos de teclado. Termina al cerrar la pestaña
o con Ctrl+C.

Como adaptador de la arena sigue su protocolo: abre el documento una vez y dibuja cada página pedida
con el lado mayor a `LADO_PX` píxeles en `PREFIJO_pN.ppm`, con una línea JSON por paso.

```sh
h1st0ry fichero.pdf 1008 salida 1 2 3
```

## Compilarlo

Hace falta Rust 1.90 o posterior (probado con 1.100.1). Nada más: ni compilador de C ni bibliotecas.

```sh
cargo build --release                                           # el sistema en el que estés
cargo build --release --target x86_64-unknown-linux-musl       # estático, x86-64
cargo build --release --target aarch64-unknown-linux-musl      # estático, ARM64
cargo install --git https://github.com/felipe9962/h1st0ry-pdf --locked --bin h1st0ry h1st0ry
```

El binario queda en `target/release/h1st0ry` (o `target/<destino>/release/h1st0ry`). Los dos destinos
musl se enlazan con `rust-lld` (está en `.cargo/config.toml`), así que se cruzan sin herramientas de C.
En macOS con Apple Silicon basta el primer comando.

Pruebas: `cargo test --release --workspace`.

## Qué entiende

- **Estructura**: tablas y flujos de referencias cruzadas, flujos de objetos, actualizaciones
  incrementales, reconstrucción de ficheros dañados, árboles de páginas de cualquier profundidad,
  herencia de atributos, `/UserUnit`, cifrado estándar.
- **Filtros**: Flate (propio, con descompresión en paralelo de flujos enormes), LZW, ASCII85, ASCIIHex,
  RunLength, predictores PNG y TIFF, DCT (JPEG de línea base y progresivo), JPX (JPEG 2000), JBIG2,
  CCITT grupos 3 y 4 y Brotli (`/BrotliDecode`, el filtro nuevo de PDF, con su diccionario opcional).
- **Contenido**: todos los operadores de trazado, recorte, texto, imágenes (también en línea),
  formularios, patrones de mosaico y de sombreado, contenido opcional (capas) y anotaciones: con su
  apariencia cuando la traen y, cuando no, dibujadas a partir de su diccionario (resaltados,
  subrayados, tachados, rectángulos, elipses, polígonos, líneas con sus puntas, trazos a mano y
  notas de texto). Las anotaciones que no giran con la página (`NoRotate`) se quedan derechas.
- **Formularios rellenables**: los campos sin apariencia se escriben a partir de su valor (texto de
  una o varias líneas, casillas en peine, contraseñas, listas y desplegables con sus filas elegidas,
  casillas y botones de opción con su marca, botones con su rótulo, fondo, borde y giro), con la
  fuente y el tamaño que pide el formulario; y si el formulario avisa de que sus valores se pusieron
  sin redibujarlos (`/NeedAppearances`), se redibujan, que es lo que deja un programa que rellena
  formularios sin abrirlos. El hebreo y el árabe se escriben de derecha a izquierda, con los números
  y las palabras latinas en su orden, y las letras árabes toman la forma que les toca según sus
  vecinas.
- **Fuentes**: Type 1, CFF, TrueType, OpenType, Type 0 con CMaps predefinidos e incrustados, Type 3.
  Las 14 estándar sin incrustar se dibujan con TeX Gyre y Liberation, que van dentro del binario; las
  demás que el documento no trae, con la fuente de ese nombre si está instalada en el sistema.
- **Color**: DeviceGray, RGB y CMYK, CalGray, CalRGB, Lab, ICCBased (los perfiles de matriz y
  curvas, RGB y de grises, se aplican; los de tablas van por su alternativa), Indexed, Separation y
  DeviceN; funciones de tipo 0, 2, 3 y 4 (las PostScript se compilan a un núcleo vectorial, con AVX2
  en x86-64 y NEON en ARM64). El CMYK sin perfil pasa por un modelo de imprenta (ganancia de punto,
  mezcla de Neugebauer y Yule-Nielsen), no por la resta ingenua de tintas.
- **Sombreados**: los siete tipos, incluidas las mallas de Gouraud y de parches de Coons y de producto
  tensorial.
- **Transparencia**: opacidad, los dieciséis modos de fusión, grupos aislados y de exclusión
  (*knockout*) y máscaras suaves de alfa y de luminosidad.
- **Texto para personas**: extracción en orden de lectura, búsqueda y capa de selección.

## Cómo está hecho

Diecisiete *crates* pequeños en `crates/`, cada uno con una tarea:

| Crate | Qué hace |
|---|---|
| `h1-core` | Objetos, analizador, documento, filtros, Deflate en paralelo, geometría, trazos, rasterizador por área cubierta y reparto del trabajo entre núcleos |
| `h1-render` | Intérprete del contenido, estado gráfico, compositor, cinta de órdenes por bandas, texturas de formularios y patrones, niveles de detalle |
| `h1-font`, `h1-ttf`, `h1-cff` | Fuentes del PDF, programas TrueType/OpenType, CFF y Type 1, fuentes de reserva |
| `h1-image`, `h1-jpeg`, `h1-jpx`, `h1-jbig2`, `h1-fax` | Imágenes y sus decodificadores, remuestreo exacto por áreas |
| `h1-color`, `h1-ps` | Espacios de color, funciones y el compilador de funciones PostScript |
| `h1-mesh` | Sombreados de malla |
| `h1-crypt` | Descifrado (RC4, AES-128 y AES-256, MD5, SHA-2) |
| `h1-brotli` | Descodificador Brotli (RFC 7932) |
| `h1-view` | Servidor local del visor, búsqueda, texto y PNG |
| `h1-cli` | El programa `h1st0ry` |

Algunas ideas del motor:

- **Todo en paralelo y por bandas.** El contenido se convierte en una cinta de órdenes por bandas
  horizontales que se rasterizan y componen en todos los núcleos; el contenido grande se lee a trozos
  mientras se dibuja, venga como venga: en un flujo Deflate enorme (que además se descomprime a
  trozos), en miles de flujos pequeños, sin comprimir, con más filtros encima o dentro de un
  formulario. Dónde se corta cada trozo no depende de qué hilo llegue antes: la misma página da los
  mismos píxeles cada vez.
- **Cobertura exacta por área**, no por muestreo: el borde de cada figura aporta a cada píxel la
  fracción exacta que cubre.
- **Recortes que no se calculan hasta que alguien pinta.** Un recorte solo (o cortado por un rectángulo)
  se aplica con su área exacta; cuando se encadenan varios, la cadena entera se resuelve sobre 8 × 8
  muestras por píxel, así que las figuras que comparten un borde no lo van comiendo una tras otra. Lo
  que se pinta debajo conserva sus propios bordes, con su área exacta: un nido que no corta nada no los
  cambia.
- **Un segundo pase más fino cuando hace falta.** La cobertura por píxel no basta cuando muchos bordes
  distintos caen en los mismos píxeles (tramas de guiones, figuras encajadas). El motor lo mide
  mientras dibuja y, si pasa, repite la página a 4 × 4 y la reduce, salvo que el trabajo que cuenta (no
  el reloj) diga que saldría demasiado cara. Como red de seguridad, si los dos pases pasan de 40 s se
  queda con el primero.
- **Niveles de detalle**: lo que queda muy por debajo del píxel (trazos finísimos, glifos diminutos,
  mosaicos microscópicos) se integra como tinta en vez de dibujarse pieza a pieza, con el mismo
  resultado medio; también bajo un recorte, de una figura o de varias encadenadas, que deja pasar de
  cada píxel la parte que no tapa. Un trazo es una sola figura por muchas veces que su path pase por la misma línea, así
  que cada línea de un trazo fino se deposita una vez, se escriba desde el extremo que se escriba
  (dos que solo se pisan en parte, o que casi coinciden, siguen sumándose). Las marcas opacas de un mismo color que no pasan de un píxel y van seguidas (el millón
  de puntos de un plóter) se reúnen sobre una rejilla de muestras: cien puntos en la misma mitad de un
  píxel cubren esa mitad, no casi todo.
- **Figuras que comparten un borde.** Dos bordes en el mismo píxel que son uno visto desde sus dos
  lados se pintan cada uno en su parte del píxel: entre baldosas que se tocan no queda la línea pálida
  que deja componer coberturas como si fueran independientes.
- **Nunca abortar**: límites de memoria y de tiempo, y cada página se dibuja a salvo de los pánicos de
  las demás.

Variables de entorno del adaptador: `H1ST0RY_FINO=nunca|siempre` quita o fuerza el segundo pase y
`H1ST0RY_TRAZA=1` cuenta en la salida de errores si lo hubo.

## Medidas

En la máquina de desarrollo (Intel i5-7500T de 4 núcleos, Linux), con los PDFs de la arena generados
con la semilla de pruebas de su última ronda y el corpus de pdf.js:

| Eje | Resultado |
|---|---|
| Monstruos | las 16 sesiones dentro del límite, con sus testigos y sus figuras sueltas |
| Conformidad | 98 de 98 |
| Estabilidad | los 120 casos hostiles y los 150 ficheros del fuzz sin caerse ni colgarse |
| Páginas corrientes | 320 de 320 |
| PDFs reales (pdf.js, 813 páginas con consenso) | 810 como los lectores maduros |
| ARM64 (binario estático bajo QEMU) | los mismos píxeles que en x86-64 en 21 páginas de los monstruos, la gigante entre ellas, sin el segundo pase |

Las notas de verdad son las que mida la arena en su máquina y con su semilla.

## Licencia

MIT o Apache-2.0, a elegir. Los datos de terceros que van en el binario (fuentes y CMaps) están en
[NOTICE.md](NOTICE.md).

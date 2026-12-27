<img src="assets/icon.svg" width="64" height="64" alt="">

# H1st0ry PDF

Creado por [felipe9962](https://github.com/felipe9962) · licencia [Apache-2.0](LICENSE), con el aviso de
autoría de [NOTICE](NOTICE).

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
  demás que el documento no trae, con la fuente de ese nombre si está instalada en el sistema. Un glifo
  TrueType se dibuja desde donde su fuente dice que empieza, y un código para el que una fuente
  TrueType incrustada no tiene glifo dibuja el primero de la fuente.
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
  trozos), en miles de flujos pequeños, sin comprimir, con más filtros encima, dentro de un
  formulario o de un grupo de transparencia. Dónde se corta cada trozo no depende de qué hilo llegue
  antes: la misma página da los mismos píxeles cada vez. Cuando ese contenido ocupa megabytes en el
  fichero, al empezar la página se avisa al sistema de que se va a leer entero: un fichero que aún
  no está en memoria se lee así de un tirón, y no a saltos por donde cada hilo lo toca primero. Las
  fuentes que nombra el contenido de una
  página se leen a la vez, entre todos los núcleos, antes de ejecutarlo, y un perfil de color que el
  documento nombra en cada página y en cada imagen se lee una vez.
- **Las imágenes, entre todos los núcleos y al tamaño al que se ven.** Lo que hay en un JPEG entre dos
  marcas de reinicio no depende de lo demás, así que cada tramo lo lee un hilo; y mientras se lee un
  lote de filas, el anterior se pasa a muestras y el de antes a píxeles, de modo que el JPEG sin
  marcas, que solo puede leer un hilo, tampoco tiene a los demás esperando. Sale lo mismo, byte a
  byte, que leyéndolo en orden, también de un fichero estropeado. Cuando la imagen se va a ver a la
  mitad de su tamaño o menos se le pide a su descodificador a la mitad, a un cuarto o a un octavo,
  mientras quede una muestra por píxel: es la imagen hecha con las frecuencias bajas de cada bloque,
  sin el detalle que no se iba a ver, y una fracción del trabajo. Lo que queda por reducir se reduce
  con la media exacta por áreas, también cuando la imagen y su máscara van en rejillas distintas. Las
  imágenes giradas o en espejo las colocan entre todos los hilos, unas filas cada uno, y las máscaras
  suaves se hacen igual. Y la imagen que se dibuja no más pequeña de lo que es se hace por filas:
  cada píxel toma, como mucho, de dos muestras a lo ancho y de dos a lo alto, lo que suma cada fila
  de muestras se calcula una vez y cada fila de píxeles sale derecha a su sitio, con cada valor
  multiplicado y sumado en el mismo orden que por el camino largo: los mismos píxeles, bit a bit.
  Las imágenes que dibuja una página se leen todas a la vez antes de dibujar la primera: el contenido
  que sigue se recorre una vez para saber cuáles son y a qué tamaño las deja su matriz, y cada una la
  descodifica un hilo. Sale lo mismo que leyéndolas una a una, y todo ocurre dentro del tiempo de la
  página. Y la imagen que trae una opacidad para cada muestra (una máscara suave o un estarcido en su
  misma rejilla) se pinta también por filas, cada banda en su hilo, sin hacer antes la imagen entera:
  los mismos píxeles, bit a bit. La imagen girada un cuarto de vuelta se guarda como viene, y cada
  banda toma de ella las filas que le tocan en vez de esperar a la imagen entera ya girada; la que va
  inclinada suma las muestras que caen en cada píxel tal como están, sin la tabla de sumas que antes
  se hacía de toda ella. También aquí, los mismos píxeles.
- **La página, en bloques de memoria aparte.** Una página grande no se pinta en un solo bloque que
  todos los hilos tocan: cada hilo escribe sus filas en bloques suyos, y la página se entrega en
  trozos que van uno detrás de otro y que juntos son, byte a byte, la página en un solo bloque. Cuando
  se para el reloj de la página todos los hilos han acabado y todos sus bytes están hechos; después
  solo se escriben en el fichero.
- **El contenido se lee a bloques, no carácter a carácter.** Un primer paso vectorial (AVX2 en
  x86-64, NEON en ARM64) marca dónde empieza cada palabra de un bloque entero; el segundo lee cada
  número de una vez y busca cada operador en una tabla. Lo que no es corriente (cadenas con escapes,
  diccionarios, números escritos de formas raras) va por el lector general, que dice lo mismo.
- **Cobertura exacta por área**, no por muestreo: el borde de cada figura aporta a cada píxel la
  fracción exacta que cubre.
- **Las letras, por su carril.** El barrido da el área exacta de cualquier contorno, también del que
  se cruza o pasa dos veces por el mismo sitio, y lo paga en cada fila: cadenas que cortar, que
  ordenar y que distinguir. Una letra cuyo contorno da una sola vuelta a todo lo que encierra no
  necesita nada de eso: el área que cada arista deja a su derecha, sumada píxel a píxel, ya es la
  cobertura. Que un contorno sea así no depende de dónde se pinte, ni de su tamaño ni de su giro, así
  que se averigua una vez, sobre el polígono que lo representa (uno por escalón de tamaño, cada uno
  el doble de fino que el anterior y tan pegado a las curvas como el contorno que se corta para la
  página), y ese mismo polígono, llevado a su sitio, es el que se rellena cada vez. Las letras que no
  tienen nada en común se suman igual, de modo que una línea entera es una sola figura; las que se
  pisan, o de las que no se sabe, van al barrido de siempre y lo suyo se suma a lo demás. De una
  letra no se guarda más que su polígono, que comparten todas sus apariciones mientras dura el
  proceso (también de una página a la siguiente), y la matriz que la coloca: las filas se hacen
  cuando se piden.
- **Bandas que no pasan por donde no cae nada.** Una banda se borraba, se pintaba y se pasaba a
  bytes de punta a punta, aunque en una página de texto casi todo es papel: los márgenes, el hueco
  entre líneas y, muchas veces, debajo de todo, un cuadro blanco del tamaño de la página que es
  pintura como otra cualquiera. Ahora la banda empieza siendo lo que tendría después del papel, o de
  la pintura opaca que la cubre entera antes que nada, y solo se prepara, se pinta y se pasa a bytes
  el tramo de cada fila al que llega alguna figura; lo demás se rellena con lo que da el papel o ese
  color, que son los mismos bytes de antes. Pintar con un color opaco donde no hay nada debajo es
  poner el color, bit a bit, y la fila de una figura que cae entera en un tramo liso de su recorte
  se deposita tramo a tramo.
- **El texto, sin trabajo repetido.** Una fuente TrueType incrustada se recorre una vez: dónde
  están sus tablas se apunta la primera vez que se pregunta, y sus programas se ejecutan una vez
  por fuente, no por letra. Las muestras de texto que van seguidas con la misma pintura y el mismo
  recorte, y que no tocan ningún píxel de las anteriores, son una sola figura que se deja para los
  hilos que pintan las bandas, en lotes de más o menos los mismos contornos; también las letras
  trazadas, o rellenas y trazadas. Una fuente del sistema no se lee entera: se le pide al sistema
  que muestre el fichero en memoria, y de una colección de cien megabytes solo se llegan a leer las
  tablas de una cara y los contornos de las letras que salen. Los contornos compactos (CFF) se leen
  donde están, sin copiar la tabla, sea de una fuente del sistema, de las que van en el binario o de
  una incrustada. Y una letra que se pide por su nombre se encuentra por la suma de las letras del
  nombre: la lista de nombres de Adobe lleva su tabla hecha al compilar, y la de cada fuente se hace
  de una pasada, donde antes se ordenaban sus mil nombres la primera vez que se preguntaba por uno.
- **Recortes que no se calculan hasta que alguien pinta.** Un recorte solo (o cortado por un rectángulo)
  se aplica con su área exacta; cuando se encadenan varios, la cadena entera se resuelve sobre 8 × 8
  muestras por píxel, así que las figuras que comparten un borde no lo van comiendo una tras otra. Lo
  que se pinta debajo conserva sus propios bordes, con su área exacta: un nido que no corta nada no los
  cambia. Y cuando lo que se pinta dentro de cada recorte deja ver lo de debajo o se mezcla con ello,
  cada muestra lleva la cuenta de las capas que tiene encima, que son las de los recortes en los que
  está: con cualquier opacidad y cualquier modo de mezcla, en la página, dentro de un grupo de
  transparencia (también *knockout*) o bajo una máscara suave.
- **Lo que tapa cuenta por lo que tapa, no por cómo está escrito.** Cuando cada recorte de una cadena
  larga trae debajo algo que no deja ver lo anterior, de cada muestra solo importa la última capa. Vale
  para el relleno de cualquier contorno que cubra el recorte (un rectángulo girado, un path cualquiera,
  un relleno con su trazo), para un sombreado, un patrón, un mosaico o una imagen opacos, y también
  cuando la capa llega en piezas que cubren solo una parte: cada pieza se queda con sus muestras y la
  cadena se recorre una vez. Una imagen de una sola muestra es el relleno de su cuadrado, y un trazo
  que no llega a tocar el recorte no se dibuja.
- **La página es un grupo y el papel va al final.** Lo que se pinta se mezcla con lo que ya había
  pintado debajo, y donde no había nada no hay con qué mezclarse: un modo de mezcla sobre papel sin
  pintar deja el color tal cual, diga o no la página cuál es su grupo, y en un píxel pintado a medias
  se mezcla la parte pintada. El blanco del papel se pone una vez, debajo de todo, al entregar la
  imagen.
- **Lo que no cambia nada no cuesta nada.** Una máscara suave que lo deja pasar todo se nota al
  dibujarla y se quita, y lo de dentro de un grupo de transparencia se dibuja por los mismos caminos
  que fuera de él.
- **Un segundo pase más fino cuando hace falta.** La cobertura por píxel no basta cuando muchos bordes
  distintos caen en los mismos píxeles (tramas de guiones, figuras encajadas). El motor lo mide
  mientras dibuja y, si pasa, repite la página a 4 × 4 y la reduce, salvo que el trabajo que cuenta (no
  el reloj) diga que saldría demasiado cara. Como red de seguridad, si el segundo pase no acaba
  dentro del tiempo de la página (sin plazo, si los dos pasan de 40 s) se queda con el primero.
- **Más fino solo donde hace falta.** Un sombreado definido por una función se calcula más fino en
  los píxeles donde su color se tuerce, y a la función se le pregunta por el centro de cada píxel
  hallado por el camino de la página: el sitio del píxel en la página y, de ahí, la matriz del
  sombreado deshecha (con el inverso exacto de cada escala cuando la matriz es de ejes o de cuartos
  de vuelta). Una celda de patrón que se rellena con patrones propios recibe más texeles; un grupo
  que solo coloca otros formularios, alguno más de una vez, se compone a cuatro muestras por píxel,
  por tiras; un trozo de una figura muy apretada se muestrea en más líneas por fila de píxeles,
  tantas más cuanto más apretada, y un trazo mucho más fino que el píxel es la misma tinta en la
  textura de un grupo que en la página.
- **Niveles de detalle**: lo que queda muy por debajo del píxel (trazos finísimos, glifos diminutos,
  mosaicos microscópicos) se integra como tinta en vez de dibujarse pieza a pieza, con el mismo
  resultado medio; también bajo un recorte, de una figura o de varias encadenadas, que deja pasar de
  cada píxel la parte que no tapa, dentro de un grupo de transparencia, bajo una máscara suave y con
  un modo de mezcla. Un trazo es una sola figura por muchas veces que su path pase por la misma línea, así
  que cada línea de un trazo fino se deposita una vez, se escriba desde el extremo que se escriba
  (dos que solo se pisan en parte, o que casi coinciden, siguen sumándose). Las marcas opacas de un mismo color que no pasan de un píxel y van seguidas (el millón
  de puntos de un plóter) se reúnen sobre una rejilla de muestras: cien puntos en la misma mitad de un
  píxel cubren esa mitad, no casi todo.
- **Los guiones, uno a uno mientras quepan.** Una trama de guiones más fina que el píxel es su tono
  medio; los que se ven se dibujan uno a uno, con su sitio exacto. Lo que cuesta dibujarlos se sabe
  por las longitudes de las líneas, sin hacer ni un guion, y se lleva la cuenta de toda la página: si
  una página trae más guiones de los que caben en sus píxeles muchas veces, los más finos de los que
  van llegando pasan a ser su tono, de más fino a menos, y la página acaba. La cuenta va en el orden
  del contenido, lo lea quien lo lea: los mismos píxeles cada vez. Y una línea repetida dentro de un
  mismo trazo se traza una vez, con guiones o sin ellos.
- **Figuras que comparten un borde.** Dos bordes en el mismo píxel que son uno visto desde sus dos
  lados se pintan cada uno en su parte del píxel: entre baldosas que se tocan no queda la línea pálida
  que deja componer coberturas como si fueran independientes.
- **Nunca abortar, y acabar siempre**: límites de memoria y de tiempo, y cada página se dibuja a salvo
  de los pánicos de las demás. Una página que no se acaba de leer en su plazo se entrega con lo que
  dio tiempo a leer, pintado, y lo dice (`"parcial":true` en su línea), igual que en el visor: mejor
  media página que ninguna. El plazo se mira también dentro de una sola figura o de un solo trazo
  que pidan horas. Y la memoria se cuenta: el programa lleva la cuenta de los bloques grandes que
  están vivos, y un fichero puede nombrar una fuente, un formulario, una máscara o una imagen
  distintos en cada operador, megas en el fichero y gigas en memoria. Cuando una página ha tomado
  2 GB más de los que había al empezarla (128 MB por hilo donde hay más de 16, hasta 4 GB) suelta
  lo que se puede volver a hacer y pinta lo que lleva leído, y sigue con el mismo dibujo; si lo que
  tiene en uso pasa del doble, se entrega como está, parcial. Lo que se pinta fuera de orden y espera su turno tiene su propio tope: pasado, la
  página se lee en orden. El contenido de una página tampoco se tiene entero cuando abulta: una
  página puede nombrar miles de veces el mismo flujo de unos KB que se infla en megas, y entonces
  se lee flujo a flujo, con lo que se descodifica por adelantado contado en bytes y no en flujos; y
  los filtros de un flujo dan entre todos lo que podría dar uno solo, no cada uno otro tanto. El
  plazo llega también dentro de una imagen: un JPEG progresivo puede traer cientos de pasadas sobre
  toda la imagen en unos KB, y los descodificadores de JPEG, JPEG 2000 y JBIG2 miran el reloj entre
  pasadas, entre teselas y según trabajan, y lo que no llega a tiempo no se pinta a medias. Los
  flujos de objetos que se tienen descodificados se sueltan con lo demás cuando la página anda
  justa de memoria. Tampoco un operador solo se lleva la página: una cadena de texto puede tener
  cientos de millones de letras en un fichero de un KB, y se muestra a trozos de unos miles, con
  el reloj y la memoria mirados entre uno y otro y lo reunido pintado según viene, de modo que ni
  las letras ni sus contornos están nunca todos en memoria; y tras un operando que ocupa megas se
  mira el reloj sin esperar a que toque. Y queda un último recurso para lo que no mire el reloj:
  si una página no ha acabado 8 segundos después de su tiempo para leerse y pintarse, hay vivos
  más de 12 GB en bloques grandes, o el sistema cuenta al programa más de 16 GB en uso además del
  fichero, el programa acaba con un error en su línea (`"error":"no se acaba a tiempo"`,
  `"pide demasiada memoria"`) en vez de quedarse colgado.

Variables de entorno del adaptador: `H1ST0RY_FINO=nunca|siempre` quita o fuerza el segundo pase,
`H1ST0RY_TRAZA=1` cuenta en la salida de errores si lo hubo y la memoria que llegó a tener viva, y
`H1ST0RY_PLAZO=segundos` cambia el plazo para leer cada página (24 si no se dice; `0`: el que haga
falta). Pasado el plazo, lo leído se pinta durante otro tanto, 6 segundos como mucho. Abrir el
documento sale del tiempo de la primera página que se dibuja.

## Medidas

En la máquina de desarrollo (Intel i5-7500T de 4 núcleos, Linux), con los PDFs de la arena generados
con la semilla de pruebas de su última ronda, el corpus de pdf.js y los mil PDFs de internet de su
sorteo:

| Eje | Resultado |
|---|---|
| Monstruos | las 16 sesiones de la ronda dentro del límite, con sus testigos y sus figuras sueltas, a 0,13 niveles de media de sus respuestas (la 0.1.10, a 0,20), byte a byte como con la 0.1.11 y la 0.1.12 |
| Conformidad | 99 de 99 |
| Estabilidad | los 152 casos hostiles y los 150 ficheros del fuzz sin caerse ni colgarse |
| Páginas corrientes | 320 de 320 |
| PDFs reales (pdf.js) | 790 de las 795 páginas que aquí juzgan MuPDF y Poppler, los dos jueces que hay en esta máquina (la arena, con sus cuatro, dio por buenas a la 0.1.10 las 795) |
| PDFs de internet | las seis primeras páginas de cada uno de los mil (3376) salen byte a byte como con la 0.1.10, la 0.1.11 y la 0.1.12; a la 0.1.10 la arena le dio por buenas las 2429 que juzga |
| Primera página de un documento (1000 px, el menor tiempo de nueve) | la de uno que pide una fuente japonesa sin traerla baja de 15,4 ms con la 0.1.12 a 9,2 ms, y de 70,7 a 10,6 ms con una colección CJK de 117 MB instalada; una con una imagen inclinada unos grados, de 41,9 a 25,4 ms; la suma de las 57 que la arena abre de una en una, de 770 a 734 ms (el menor de cinco) |
| Páginas con varias imágenes (1000 px, el menor tiempo de cinco) | una con ocho baja de 57,5 ms con la 0.1.11 a 41,4 ms; otra con siete, de 25,4 a 17,3 ms; una con nueve, de 89,0 a 61,2 ms |
| Trabajo de CPU en los monstruos de sombreados por función | el oráculo baja de 4,1 s con la 0.1.10 a 1,2 s; el firmamento, de 50 s a 0,6 s; el enigma, de 15,3 s a 7,5 s |
| ARM64 (binario estático bajo QEMU) | los mismos píxeles que en x86-64 en las 16 sesiones de los monstruos, la gigante entre ellas, sin el segundo pase |

Las notas de verdad son las que mida la arena en su máquina y con su semilla.

## Licencia

H1st0ry PDF lo ha creado y lo mantiene [felipe9962](https://github.com/felipe9962). Se publica con la
licencia [Apache-2.0](LICENSE): puedes usarlo, cambiarlo y redistribuirlo, también dentro de otro
programa y con otro nombre, con las condiciones de su sección 4:

- dar una copia de la licencia;
- decir, en los ficheros que cambies, que los has cambiado;
- conservar los avisos de autoría del código, y
- llevar una copia legible del aviso de [NOTICE](NOTICE), que dice de quién es y de dónde viene, en tu
  propio NOTICE, en tu documentación o donde tu programa muestre los avisos de terceros.

Los nombres «H1st0ry» y «H1st0ry PDF» no entran en la licencia más que para decir de dónde viene una
obra derivada. `h1st0ry --version` y el cuadro de datos del documento del visor llevan ese mismo crédito.

Las versiones hasta la 0.1.7 se publicaron con licencia MIT o Apache-2.0, a elegir, y así siguen. Los
datos de terceros que van en el binario (fuentes y CMaps) están en [TERCEROS.md](TERCEROS.md).

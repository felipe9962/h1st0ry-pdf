# Entrada en pdf-arena

Lo que lleva el PR a [pdf-arena](https://github.com/devruso-php-caca/pdf-arena) para medir H1st0ry
PDF. El binario `h1st0ry` ya es el adaptador (protocolo `estandar`), así que no hay nada que copiar a
`medir/adaptadores/`: Cargo baja el motor de este repositorio en una etiqueta fija y lo compila.

El repositorio es público y la etiqueta que se mide es `v0.1.13`: Cargo lo baja sin credenciales desde
la máquina de la arena.

## 1. La ficha: `medir/contrincantes/h1st0ry.json`

El fichero [`h1st0ry.json`](h1st0ry.json) de esta carpeta.

## 2. La receta, en `compilar()` de `medir/arena.py`

Dentro del bloque `if cargo:`, junto a las de los demás motores en Rust:

```python
        # H1st0ry PDF: motor propio en Rust sin dependencias; su binario `h1st0ry` ya es el adaptador.
        dir_h1st0ry = os.path.join(LECT, 'h1st0ry')
        trabajos.append(('h1st0ry', ['sh', '-c', shlex.join([
            'env', f'CARGO_HOME={os.path.join(LECT, "rust", "cargo")}',
            f'RUSTC={os.path.join(os.path.dirname(cargo), "rustc")}', cargo, 'install',
            '--git', 'https://github.com/felipe9962/h1st0ry-pdf.git', '--tag', H1ST0RY_TAG,
            '--locked', '--force', '--root', dir_h1st0ry, '--bin', 'h1st0ry', 'h1st0ry']) + ' && ' +
            shlex.join(['cp', os.path.join(dir_h1st0ry, 'bin', 'h1st0ry'), os.path.join(BIN, 'h1st0ry')])]))
```

y, con las demás constantes de versiones, `H1ST0RY_TAG = 'v0.1.13'`.

## 3. El párrafo de `TEXTO_LECTORES`

```
- **[H1st0ry PDF](https://github.com/felipe9962/h1st0ry-pdf)** (Apache-2.0): motor propio en Rust, escrito desde la especificación, sin MuPDF ni PDFium y sin dependencias (solo la biblioteca estándar): analizador, Deflate, intérprete, fuentes (Type 1, CFF, TrueType, Type 3), imágenes (JPEG, JPEG 2000, JBIG2, CCITT), color, sombreados, transparencia y rasterizador por área cubierta. Cargo lo descarga de su repositorio en la etiqueta fijada en `medir/arena.py` y lo compila; su binario `h1st0ry` ya es el adaptador. Dibuja con todos los núcleos: lee a trozos el contenido grande mientras dibuja, venga en un flujo o en miles, comprimido o no y también dentro de un formulario o de un grupo de transparencia, y reparte la página en bandas. Lo que queda muy por debajo del píxel (trazos, glifos, mosaicos) lo integra como tinta, también bajo recortes, uno o varios encadenados, dentro de grupos de transparencia, bajo máscaras suaves y con modos de mezcla; de un trazo fino, cada línea una sola vez aunque su path la repita. El borde que comparten dos figuras lo pinta de cada una en su parte del píxel. Compila las funciones PostScript (tipo 4) a un núcleo vectorial (NEON en ARM64, AVX2 en x86-64), y a la función de un sombreado le pregunta por el centro de cada píxel hallado por el camino de la página: el sitio del píxel en la página y, de ahí, la matriz del sombreado deshecha. Mide mientras dibuja cuántos bordes distintos caen en los mismos píxeles y, si son muchos, la repite a 4 × 4 y la reduce, salvo que el trabajo contado en el primer pase (no el reloj) diga que saldría demasiado cara; como red de seguridad, si el segundo pase no acaba dentro del tiempo de la página se queda con el primero. Los recortes encadenados no los calcula hasta que algo pinta dentro, y entonces resuelve la cadena entera sobre 8 × 8 muestras por píxel, también cuando lo que se pinta dentro deja ver lo de debajo o se mezcla con ello (cualquier opacidad y modo de mezcla, dentro de grupos, también knockout, y bajo máscaras suaves). Una máscara suave que lo deja pasar todo la quita. Las imágenes y los mosaicos los pinta por filas, sin convertirlos enteros antes, también las imágenes que traen una opacidad para cada muestra; una imagen girada un cuarto de vuelta la guarda como viene, y cada banda junta en su hilo las filas que pinta. Las imágenes que dibuja una página las lee todas a la vez antes de dibujar la primera, cada una en un hilo y al tamaño al que su matriz dice que se va a ver, dentro del tiempo de la página: cuando para el reloj no queda ninguna a medias. Las letras cuyo contorno da una sola vuelta a lo que encierra no pasan por el barrido: suma, píxel a píxel, el área que deja cada arista de un polígono de la letra que guarda mientras dura el proceso; las que se pisan van al barrido. Una banda de figuras lisas empieza siendo el papel, o la pintura opaca que la cubre entera, y solo se pinta y se pasa a bytes el tramo de cada fila al que llega alguna figura. Un JPEG lo lee por tramos entre marcas de reinicio, cada tramo en un hilo, mientras el lote anterior se pasa a muestras y a píxeles (los mismos bytes que leyéndolo en orden), y lo pide a su descodificador a la mitad, a un cuarto o a un octavo cuando se va a ver así de pequeño y queda una muestra por píxel. Una página grande la pinta en bloques de memoria aparte, cada hilo en los suyos, y la entrega en trozos seguidos: cuando para el reloj todos los hilos han acabado y están todos sus bytes. Cuando el contenido de una página ocupa megabytes en el fichero, al empezar a dibujarla, ya con el reloj en marcha, avisa al sistema de que lo va a leer entero (`madvise`), para que un fichero que no está en memoria se lea de un tirón y no a saltos. Las fuentes TrueType que guardan sus glifos en piezas las monta con los programas de la propia fuente. Las 14 fuentes estándar sin incrustar las dibuja con TeX Gyre, que lleva dentro; las demás que el documento no trae, con la del sistema si está instalada, y el fichero de esa fuente lo mapea en memoria en vez de leerlo entero. Cada página tiene 24 s para leerse y hasta 6 más para pintar lo leído; pasado eso la entrega como está y lo dice (`"parcial": true`). Lleva la cuenta de la memoria que tiene viva: cuando una página toma 2 GB suelta lo que puede volver a hacer y pinta lo que lleva leído, y al doble la entrega como está. El reloj y la memoria se miran también dentro de una sola figura, de una imagen y de una cadena de texto; como último recurso, si una página no acaba 8 s después de su tiempo o el programa pasa de 12 GB vivos, termina con un error limpio.
```

## Comprobarlo antes

Con el repositorio de la arena clonado y sus PDFs generados (`python3 generar.py todos --semilla N`):

```sh
cargo build --release
cd pdf-arena/medir
/ruta/a/h1st0ry ../out/singularidad_fractal.pdf 1008 /tmp/fractal 1
```

Y `tools/arena_check.py` de este repositorio pasa los corpus de conformidad (las pruebas lisas) y de
estabilidad de la arena con el binario que se le diga. Las rejillas de JBIG2 y las páginas corrientes se
miden con los programas de la arena (`medir/conformidad.py` y `medir/paginas_corrientes.py`), con el
binario copiado a `lectores/bin/h1st0ry`.

<img src="assets/org.zero.Fotos-512.png" width="104" alt="">

# Fotos Zero

Visor local en Rust para Wayland. Usa el rasterizador de [zero-engine](zero-engine) y comparte controles con Vídeo Zero. La carga se ejecuta en un hilo de trabajo. Al recorrer una carpeta se omiten peticiones pendientes obsoletas. Se conserva una vista escalada de la región visible para repintar los controles.

![Visor de Fotos Zero con controles de navegación y zoom](capturas/visor.png)

![Herramientas de edición de Fotos Zero](capturas/editor.png)

Para compilar se requieren Rust estable con Cargo, pkg-config, Glycin 2, GLib, GIO y Little CMS 2. El guardado de metadatos requiere Exiv2.

## Instalación

El repositorio incluye el motor de ventanas y todos los iconos. No hace falta clonar otros proyectos ni instalar GTK. En una sesión Wayland, ejecuta `./install.sh` para compilar e instalar el programa en `~/.local/bin` y registrar el lanzador y el icono en el directorio de datos del usuario. No requiere permisos de administrador.

Para probar sin instalar, ejecuta desde la raíz del repositorio

```bash
cargo build --release --locked
./target/release/fotos-zero
./target/release/fotos-zero "/ruta/foto.jpg"
```

El visor abre con la información oculta. La foto ocupa toda el área disponible y los controles flotan sobre ella en grupos translúcidos. La imagen completa ajustada al área disponible es el límite inferior de zoom. La lupa amplía la imagen y la flecha abre los porcentajes y muestra el zoom actual.

Con una ruta se explora su carpeta. Con varias se conserva el orden de selección. También admite URI locales y archivos arrastrados.

## Controles

| Acción | Control |
|---|---|
| Abrir, ventana nueva, abrir con | Ctrl+O, Ctrl+N, Ctrl+Mayús+O |
| Cambiar de imagen | ← →, Re Pág / Av Pág, Inicio / Fin |
| Ver propiedades, EXIF y carpeta | I y rueda sobre el panel |
| Zoom, ajustar, 100 % | Rueda o + y −, 0, 1 |
| Mover la ventana | Arrastrar la foto con el zoom mínimo |
| Mover la ampliación | Arrastrar o flechas. Ctrl+flecha conserva la navegación |
| Girar | R o Mayús+R |
| Recortar | E, arrastrar el área o sus esquinas, Intro para aplicar |
| Imprimir, copiar, fondo | Ctrl+P, Ctrl+C, Ctrl+F8 |
| Reflejos y deshacer | H y V en el editor, Ctrl+Z |
| Copia nueva, reemplazar original | Ctrl+Mayús+S, Ctrl+S con confirmación |
| Papelera y restaurar | Supr y confirmación, Ctrl+Z |
| Eliminación definitiva | Mayús+Supr y confirmación |
| Pantalla completa, recargar, ayuda | F11, F5, F1 |

El editor admite proporciones libres, original, cuadrada, 4:3, 3:2, 5:4 y 16:9, con orientación intercambiable. Puedes mover el área y ajustar las esquinas. La edición conserva una pila de deshacer de hasta 192 MiB, con al menos una operación aunque exceda ese tamaño. Guardar copia genera un archivo nuevo JPEG, PNG, WebP, TIFF o BMP. Reemplazar admite JPEG y PNG y traslada la versión anterior a la papelera. Se vuelve a codificar el fotograma visible. Las animaciones se exportan como imágenes fijas. Para recuperar la imagen del disco pulsa F5.

## Metadatos de la edición

**Herramientas → Conservar metadatos** está activado al abrir una foto. También conserva las coordenadas GPS cuando están presentes. Desactívalo para exportar una copia sin los metadatos de origen. El nombre del archivo y las fechas del sistema de archivos son independientes de las etiquetas internas.

| Destino | Datos que se transfieren si existen |
|---|---|
| JPEG y PNG | EXIF, XMP, IPTC, comentario compatible y perfil ICC RGB |
| TIFF | EXIF, XMP, IPTC y perfil ICC RGB |
| WebP | EXIF, XMP y perfil ICC RGB |
| BMP | Solo píxeles |

Se usa `exiv2` al guardar, sin ejecutarlo durante la navegación o el redimensionamiento. Las fuentes previstas son JPEG, PNG, WebP, TIFF, AVIF, HEIC/HEIF, JP2 y JXL según el soporte de Exiv2. Se descartan las miniaturas EXIF y XMP antiguas, se normaliza la orientación y se actualizan las dimensiones. El programa prepara y comprueba el archivo temporal antes de mover el original. Si falla la extracción o escritura, puedes cancelar o desactivar la conservación e intentarlo de nuevo.

La edición usa los píxeles sRGB de 8 bits del visor. Little CMS 2 los transforma de vuelta al espacio RGB de origen para guardar con su ICC. Los perfiles grises o CMYK se sustituyen por sRGB. Los colores recortados al pasar a sRGB no se recuperan. No hay garantía de conservación de extensiones privadas, bloques específicos del fabricante o archivos laterales.

## Dependencias

Para compilar hace falta `lcms2`. Para conservar etiquetas se necesita el comando `exiv2`. La entrada utiliza la biblioteca nativa `libglycin-2`, sus cargadores aislados y conversión ICC a sRGB. Se necesitan Glycin 2 con sus decodificadores, GLib, GIO y el entorno de aislamiento correspondiente. La animación carga fotogramas a demanda y usa un canal con capacidad de uno. Se rechazan búferes de más de 1 GiB por fotograma. Al cambiar el tamaño se muestrea la zona visible. Un hilo de trabajo calcula el filtrado bilineal tras 66 ms sin cambios y se descartan resultados obsoletos.

El panel lateral muestra datos de archivo, EXIF, XMP y coordenadas disponibles. Se pueden copiar valores y abrir coordenadas con un manejador de geo. La impresión permite ajustar orientación, tamaño, escala, márgenes y alineación en centímetros o pulgadas. El selector, abrir con, impresión y fondo requieren portales XDG. Abrir con y fondo usan el archivo del disco. Para copiar imágenes se utiliza `wl-copy`. El motor acepta `ZERO_FONT` con la ruta de una fuente si no encuentra Adwaita o DejaVu.


## Pruebas de formatos

El ensayo [formats.py](tests/formats.py) genera archivos locales, los muestra en el compositor privado y comprueba una muestra de color o de gris en el centro de la ventana.

| Familia | Formatos comprobados |
|---|---|
| Fotografía y formatos web | JPEG, PNG, WebP, GIF, APNG, AVIF, HEIC, JXL, JP2, J2K, TIFF |
| Gráficos e iconos | BMP, ICO, QOI, TGA, DDS con BC1, XBM, XPM |
| Alto rango dinámico | EXR, Radiance HDR |
| Mapas de bits portátiles | PBM, PGM, PPM |
| Vectores | SVG, SVGZ |

Se prueba la presentación inicial de cada formato. Esta prueba no mide la fidelidad HDR ni verifica cada fotograma de una animación.

La prueba de conservación de metadatos crea un JPEG orientado, con fecha, autor, coordenadas, título XMP, leyenda IPTC y perfil de color. Recorta la imagen, exporta a JPEG, PNG, WebP y TIFF y verifica los datos releyendo las etiquetas y los píxeles. Usa Adobe RGB si está instalado el perfil de colord y sRGB en caso contrario. La prueba de teclado comprueba por separado el reemplazo de un JPEG sintético mediante Ctrl+S.

## Verificación

`cargo test --locked --release` ejecuta las pruebas de Rust. Para probar el programa con un monitor virtual de Mutter usa `./tests/desktop.sh`. La prueba crea una sesión temporal de Wayland y D-Bus y utiliza archivos sintéticos. Requiere Linux, Mutter, dbus-run-session y FFmpeg, Python con PyGObject, wl-clipboard, heif-enc y opj_compress.

## Licencia y recursos

El código está disponible bajo [GPL-3.0-or-later](COPYING). El motor de ventanas procede de [Mission Center Zero](https://github.com/Maxdesigna7x/Mission-Center-Zero). Los [iconos simbólicos](media-zero/icons/README.md) conservan sus licencias de origen. El icono de la aplicación se distribuye como parte de su identidad gráfica.


## Controles superpuestos

Al salir el puntero de la ventana o tras dos segundos sin movimiento se ocultan los controles. Mueve el ratón para volver a mostrarlos. Para cambiar el intervalo, define `ZERO_UI_TIMEOUT_MS` en milisegundos antes de iniciar la aplicación, por ejemplo `ZERO_UI_TIMEOUT_MS=3500 fotos-zero`. Se admiten valores entre 100 y 3600000.

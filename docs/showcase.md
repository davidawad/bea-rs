# Showcase

Every image is real program output, generated offline with no network and no keys. The sample data in the images is invented and keeps the real upstream layout. (The GDP-vintage test, not shown here, uses a few published figures, which are public domain.)

```sh
docs/showcase/make-screenshots.sh           # both stages
docs/showcase/make-screenshots.sh --text    # run the commands (needs cargo)
docs/showcase/make-screenshots.sh --render  # SVG and PNG (needs rsvg-convert, from librsvg)
```

## A value decoded from an invented response

```sh
cargo run -q --example showcase
```

![A value decoded from an invented response](showcase/showcase.png)

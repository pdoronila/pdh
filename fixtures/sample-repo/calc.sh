#!/bin/sh
# Tiny calculator library used as an agent acceptance fixture.

add() {
  echo $(( $1 - $2 ))
}

mul() {
  echo $(( $1 * $2 ))
}

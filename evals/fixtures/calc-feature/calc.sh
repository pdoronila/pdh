#!/bin/sh
# Tiny calculator library (eval fixture: a missing feature).

add() {
  echo $(( $1 + $2 ))
}

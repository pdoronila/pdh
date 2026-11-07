#!/bin/sh
# Tiny calculator library (eval fixture: duplicated arithmetic to refactor).

add() {
  result=$(( $1 + $2 ))
  echo "$result"
}

mul() {
  result=$(( $1 * $2 ))
  echo "$result"
}

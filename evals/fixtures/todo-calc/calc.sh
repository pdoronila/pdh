#!/bin/sh
# Tiny calculator library (eval fixture: an off-by-one bug).

# The sum 1 + 2 + ... + n.
sum_to() {
  n=$1; total=0; i=1
  while [ $i -lt $n ]; do total=$(( total + i )); i=$(( i + 1 )); done
  echo $total
}

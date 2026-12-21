#!/usr/bin/env bash
identity_pattern='^[A-Za-z0-9]([A-Za-z0-9-]*[A-Za-z0-9])?(\.[A-Za-z0-9]([A-Za-z0-9-]*[A-Za-z0-9])?)+$'
valid_identifier() {
  [[ ${#1} -le 100 && "$1" =~ $identity_pattern ]]
}

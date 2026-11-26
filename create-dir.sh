#!/bin/bash

read -p "Enter directory name: " dir_name

if [ -z "$dir_name" ]; then
    echo "Directory name cannot be empty."
    exit 1
fi

if [ ! -d "$dir_name" ]; then
    mkdir -p "$dir_name"
    echo "Directory created"
else
    echo "Directory exist"
fi
#!/usr/bin/python3

import os
import random

try: 
  os.mkdir("/tmp/test")
  os.mkdir("/tmp/test_dst_1k")
except:
  pass


try: 
  for j in range(16):
    os.mkdir("/tmp/test/%02d" % j)
    for i in range(64*128):
      with open( "/tmp/test/%02d/test_%07d" % (j, i), "wb") as fi:
        sz = random.randint( 0, 1024 )
        fi.write( os.urandom(sz) )
finally: 
  pass


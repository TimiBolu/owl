"""The notes backend in Python: FastAPI over the Owl driver.

It keeps nothing itself. Every request becomes one or more of the named
queries in apps/notes/queries.oql, run on an Owl server through the driver
in drivers/python, with their values as parameters.
"""

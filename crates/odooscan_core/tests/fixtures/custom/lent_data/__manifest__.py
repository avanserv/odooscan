{
    "name": "Lent data",
    "version": "18.0.1.0.0",
    "depends": ["base"],
    "data": [
        "security/ir.model.access.csv",
        "data/tags.xml",
    ],
    "post_init_hook": "x_load_back",
    "license": "LGPL-3",
}

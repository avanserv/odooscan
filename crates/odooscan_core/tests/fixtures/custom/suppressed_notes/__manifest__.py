{
    "name": "Suppressed notes",
    "version": "18.0.1.0.0",
    "depends": ["web"],
    "data": ["security/ir.model.access.csv", "views/views.xml"],
    "assets": {"web.assets_backend": ["suppressed_notes/static/src/**/*"]},
    "license": "LGPL-3",  # odooscan: ignore[OD508]
}
